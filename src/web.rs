//! Read-only status page. Server-rendered HTML; no REST API, no JavaScript,
//! and no way to change the system from the network.

use crate::plan::{Options, Plan};
use crate::stats::{self, MemInfo, Swap, ZramStat};
use crate::system;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};

const MAX_CONNECTIONS: usize = 64;
/// Optional plain-text memory status recorded before x3mem was installed.
const BEFORE_FILE: &str = "/etc/x3mem.before";

fn gib(kb: u64) -> String {
    format!("{:.2} GiB", kb as f64 / 1_048_576.0)
}

pub fn render(
    mem: &MemInfo,
    swaps: &[Swap],
    zram: Option<&ZramStat>,
    before: Option<&str>,
) -> String {
    // The defaults are always inside the accepted range.
    let plan = Plan::new(mem.total_kb, Options::default()).expect("default options");
    let ext_kb: u64 = swaps
        .iter()
        .filter(|s| s.name == system::extension_path())
        .map(|s| s.size_kb)
        .sum();
    let zram_kb: u64 = swaps
        .iter()
        .filter(|s| s.name.contains("zram"))
        .map(|s| s.size_kb)
        .sum();
    let ratio = zram.and_then(ZramStat::ratio);
    let state = match zram {
        Some(_) => "稼働中 / Active",
        None => "未適用 / Not active",
    };
    let measured = match (zram, ratio) {
        (Some(z), Some(r)) => format!(
            "<tr><th>圧縮率(実測) / Measured ratio</th><td>{r:.2} : 1</td></tr>\
             <tr><th>圧縮して保持中 / Stored compressed</th><td>{} → {}</td></tr>",
            gib(z.original / 1024),
            gib(z.used_total / 1024)
        ),
        _ => "<tr><th>圧縮率(実測) / Measured ratio</th><td>-</td></tr>".into(),
    };
    let swap_rows: String = swaps
        .iter()
        .map(|s| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape(&s.name),
                gib(s.size_kb),
                gib(s.used_kb),
                s.priority
            )
        })
        .collect();
    let before = before
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            format!(
                "<h2>導入前 / Before x3mem</h2>\n<pre style=\"overflow-x:auto\">{}</pre>\n",
                escape(s)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<!doctype html>
<html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="refresh" content="15">
<title>x3mem - VPS virtual RAM</title>
<style>
body{{font-family:system-ui,sans-serif;max-width:44rem;margin:2rem auto;padding:0 1rem;line-height:1.6}}
table{{border-collapse:collapse;width:100%;margin:1rem 0}}
th,td{{border:1px solid #8886;padding:.4rem .6rem;text-align:left}}
.big{{font-size:2rem;font-weight:700}}
:root{{color-scheme:light dark}}
</style></head><body>
<h1>x3mem</h1>
<p>スマホの「仮想メモリ拡張」を VPS で。 / Smartphone-style virtual RAM for VPS servers.</p>
<p class="big">{state}</p>
<table>
<tr><th>物理メモリ / Physical RAM</th><td>{ram}</td></tr>
<tr><th>空き / Available</th><td>{available}</td></tr>
<tr><th>現在の公称値 / Current nominal</th><td>{nominal}</td></tr>
<tr><th>拡張の上限 / Target maximum</th><td>{target}</td></tr>
<tr><th>仮想メモリ（ディスク） / Virtual memory on disk</th><td>{extension}</td></tr>
<tr><th>zram の RAM 上限 / RAM budget</th><td>{budget}</td></tr>
{measured}
</table>
{before}<h2>2つの機能 / Two features</h2>
<p><b>メモリ圧縮</b>: データを圧縮してRAM内に置きます（zram）。<br>
<b>Memory compression</b>: data is kept compressed in RAM (zram).</p>
<p><b>仮想メモリ拡張</b>: スマホの「仮想メモリ」のように、ディスクの一部を追加のメモリとして使います。<code>--extend-percent 100</code> でRAMと同じ量が増え、約2倍になります。ディスクはRAMよりずっと遅いため、圧縮メモリの後に使われます。<br>
<b>Virtual memory extension</b>: like the RAM extension on smartphones, part of the disk is used as extra memory. <code>--extend-percent 100</code> adds as much as the RAM, about doubling it. Disk is far slower than RAM, so it is used after the compressed memory.</p>
<h2>Swap</h2>
<table><tr><th>device</th><th>size</th><th>used</th><th>priority</th></tr>{swap_rows}</table>
<p><small>物理メモリが増えるわけではありません。データを圧縮してメモリに置くため、効果は圧縮率で変わります。<br>
This does not add physical memory. Data is kept compressed in RAM, so the gain depends on how well it compresses.</small></p>
<p><a href="https://github.com/aon-co-jp/x3mem">GitHub</a></p>
</body></html>
"#,
        ram = gib(mem.total_kb),
        available = gib(mem.available_kb),
        nominal = gib(mem.total_kb + zram_kb + ext_kb),
        target = gib(mem.total_kb + plan.max_disksize_kb + ext_kb),
        extension = if ext_kb > 0 {
            gib(ext_kb)
        } else {
            "未使用 / Off".to_string()
        },
        budget = gib(plan.budget_kb),
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

async fn handle(mut stream: TcpStream) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("").split('?').next().unwrap_or("");

    let (status, body) = if method != "GET" && method != "HEAD" {
        ("405 Method Not Allowed", String::new())
    } else if !matches!(path, "" | "/" | "/x3mem" | "/x3mem/") {
        ("404 Not Found", String::new())
    } else {
        let mem = stats::meminfo()?;
        let swaps = stats::swaps()?;
        let before = std::fs::read_to_string(BEFORE_FILE).ok();
        let zram = system::zram_stat();
        let page = render(&mem, &swaps, zram.as_ref(), before.as_deref());
        ("200 OK", page)
    };
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if method != "HEAD" {
        response.push_str(&body);
    }
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

pub async fn serve(port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("x3mem status page on http://127.0.0.1:{port}/");
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(async move {
                    let _permit = permit;
                    // Slow or broken clients only cost their own slot.
                    let _ = timeout(Duration::from_secs(5), handle(stream)).await;
                });
            }
            Err(e) => {
                eprintln!("x3mem: accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_shows_state() {
        let mem = MemInfo {
            total_kb: 1_048_576,
            available_kb: 1024,
        };
        let off = render(&mem, &[], None, None);
        assert!(!off.contains("Before x3mem"));
        let with = render(&mem, &[], None, Some("used <786> MB"));
        assert!(with.contains("Before x3mem") && with.contains("used &lt;786&gt; MB"));
        assert!(off.contains("Not active"));
        assert!(off.contains("3.00 GiB"));
        let z = ZramStat {
            original: 3 << 30,
            compressed: 1 << 30,
            used_total: 1 << 30,
            limit: 0,
        };
        assert!(render(&mem, &[], Some(&z), None).contains("3.00 : 1"));
    }
}
