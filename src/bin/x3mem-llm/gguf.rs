//! Reads the header of a GGUF model file: metadata and tensor names/sizes.
//! Sizes come from the data offsets, so new quantization types need no table.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};

#[derive(Debug, Clone)]
pub struct Tensor {
    pub name: String,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct Model {
    pub arch: String,
    pub meta: HashMap<String, u64>,
    pub tensors: Vec<Tensor>,
}

impl Model {
    /// Integer metadata `<arch>.<key>`, or 0 when absent.
    pub fn get(&self, key: &str) -> u64 {
        self.meta.get(&format!("{}.{key}", self.arch)).copied().unwrap_or(0)
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn num<R: Read, const N: usize>(r: &mut R) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn u32le<R: Read>(r: &mut R) -> io::Result<u32> {
    Ok(u32::from_le_bytes(num(r)?))
}
fn u64le<R: Read>(r: &mut R) -> io::Result<u64> {
    Ok(u64::from_le_bytes(num(r)?))
}
fn string<R: Read>(r: &mut R) -> io::Result<String> {
    let len = u64le(r)?;
    if len > 1 << 24 {
        return Err(bad("string too long"));
    }
    let mut b = vec![0; len as usize];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

fn scalar_size(ty: u32) -> io::Result<i64> {
    Ok(match ty {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4..=6 => 4,
        10..=12 => 8,
        _ => return Err(bad("unknown metadata type")),
    })
}

/// Reads one value; returns it only when it is a non-negative integer.
fn value<R: Read + Seek>(r: &mut R, ty: u32) -> io::Result<Option<u64>> {
    Ok(match ty {
        4 | 5 => Some(u32le(r)? as u64),
        10 | 11 => Some(u64le(r)?),
        8 => {
            string(r)?;
            None
        }
        9 => {
            let item = u32le(r)?;
            let count = u64le(r)?;
            if item == 8 {
                for _ in 0..count {
                    let len = u64le(r)?;
                    r.seek(SeekFrom::Current(len.min(1 << 30) as i64))?;
                }
            } else {
                let n = (count.min(1 << 32) as i64) * scalar_size(item)?;
                r.seek(SeekFrom::Current(n))?;
            }
            None
        }
        _ => {
            r.seek(SeekFrom::Current(scalar_size(ty)?))?;
            None
        }
    })
}

pub fn read<R: Read + Seek>(r: &mut R) -> io::Result<Model> {
    let file_len = r.seek(SeekFrom::End(0))?;
    r.seek(SeekFrom::Start(0))?;
    if &num::<_, 4>(r)? != b"GGUF" {
        return Err(bad("not a GGUF file"));
    }
    if u32le(r)? < 2 {
        return Err(bad("GGUF v1 is not supported"));
    }
    let n_tensors = u64le(r)?;
    let n_kv = u64le(r)?;
    if n_tensors > 1_000_000 || n_kv > 1_000_000 {
        return Err(bad("implausible header counts"));
    }
    let mut model = Model::default();
    let mut align = 32u64;
    for _ in 0..n_kv {
        let key = string(r)?;
        let ty = u32le(r)?;
        if key == "general.architecture" && ty == 8 {
            model.arch = string(r)?;
        } else if let Some(v) = value(r, ty)? {
            if key == "general.alignment" && v > 0 {
                align = v;
            }
            model.meta.insert(key, v);
        }
    }
    if model.meta.get("split.count").copied().unwrap_or(1) > 1 {
        return Err(bad("split GGUF files are not supported yet"));
    }
    let mut infos = Vec::new();
    for _ in 0..n_tensors {
        let name = string(r)?;
        let dims = u32le(r)?;
        if dims > 8 {
            return Err(bad("too many dimensions"));
        }
        for _ in 0..dims {
            u64le(r)?;
        }
        u32le(r)?; // ggml type
        infos.push((u64le(r)?, name));
    }
    let data_start = r.stream_position()?.div_ceil(align) * align;
    let data_len = file_len.saturating_sub(data_start);
    infos.sort();
    for i in 0..infos.len() {
        let end = infos.get(i + 1).map_or(data_len, |n| n.0);
        let bytes = end.checked_sub(infos[i].0).ok_or_else(|| bad("truncated file"))?;
        model.tensors.push(Tensor { name: infos[i].1.clone(), bytes });
    }
    Ok(model)
}

#[cfg(test)]
pub fn sample() -> Vec<u8> {
    fn s(o: &mut Vec<u8>, v: &str) {
        o.extend((v.len() as u64).to_le_bytes());
        o.extend(v.as_bytes());
    }
    let mut o = b"GGUF".to_vec();
    o.extend(3u32.to_le_bytes());
    o.extend(2u64.to_le_bytes());
    o.extend(3u64.to_le_bytes());
    s(&mut o, "general.architecture");
    o.extend(8u32.to_le_bytes());
    s(&mut o, "toy");
    s(&mut o, "toy.block_count");
    o.extend(4u32.to_le_bytes());
    o.extend(1u32.to_le_bytes());
    s(&mut o, "tokens");
    o.extend(9u32.to_le_bytes());
    o.extend(8u32.to_le_bytes());
    o.extend(1u64.to_le_bytes());
    s(&mut o, "hi");
    for (name, off) in [("blk.0.attn_q.weight", 0u64), ("output.weight", 64)] {
        s(&mut o, name);
        o.extend(1u32.to_le_bytes());
        o.extend(16u64.to_le_bytes());
        o.extend(0u32.to_le_bytes());
        o.extend(off.to_le_bytes());
    }
    o.resize(o.len().div_ceil(32) * 32 + 96, 0);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_header() {
        let m = read(&mut io::Cursor::new(sample())).unwrap();
        assert_eq!(m.arch, "toy");
        assert_eq!(m.get("block_count"), 1);
        assert_eq!(m.tensors.len(), 2);
        assert_eq!(m.tensors[0].bytes, 64);
        assert_eq!(m.tensors[1].bytes, 32);
    }

    #[test]
    fn rejects_other_files() {
        assert!(read(&mut io::Cursor::new(b"nope....".to_vec())).is_err());
    }
}
