//! Compressed page store in GPU memory, version 2.
//!
//! Every method takes `&self`, so one store can be shared through an `Arc`.
//! A dedicated thread owns the GPU device. Compression and decompression run
//! in parallel outside the metadata lock, and striped locks make each write or
//! read atomic with respect to calls touching the same pages.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};

use crate::gpu::Device;

pub const PAGE: usize = 4096;
pub const SLOT: usize = 256;
const CLASSES: usize = PAGE / SLOT;
const STRIPES: usize = 64;
const STRIPE_PAGES: usize = 256;
const PAGES_PER_THREAD: usize = 32;

#[derive(Clone)]
enum Page {
    Zero,
    /// Data in GPU memory; `len == PAGE` means stored raw.
    Gpu { offset: usize, len: usize },
    /// Overflow kept in system memory when the arena is full.
    Host { data: Arc<[u8]> },
}

#[derive(Default)]
pub struct Usage {
    pub zero: usize,
    pub gpu: usize,
    pub gpu_bytes: usize,
    pub host: usize,
    pub host_bytes: usize,
}

fn class(len: usize) -> usize {
    len.div_ceil(SLOT) - 1
}

struct Meta {
    pages: Vec<Page>,
    free: [Vec<usize>; CLASSES],
    next: usize,
    capacity: usize,
}

impl Meta {
    fn release(&mut self, index: usize) {
        if let Page::Gpu { offset, len } = std::mem::replace(&mut self.pages[index], Page::Zero) {
            self.free[class(len)].push(offset);
        }
    }

    fn allocate(&mut self, len: usize) -> Option<usize> {
        let want = class(len);
        let size = (want + 1) * SLOT;
        if let Some(offset) = self.free[want].pop() {
            return Some(offset);
        }
        if self.next + size <= self.capacity {
            self.next += size;
            return Some(self.next - size);
        }
        // Split a larger free slot and keep the remainder.
        for larger in want + 1..CLASSES {
            if let Some(offset) = self.free[larger].pop() {
                self.free[larger - want - 1].push(offset + size);
                return Some(offset);
            }
        }
        None
    }
}

type Reply<T> = Sender<Result<T, String>>;

enum Request {
    Write(Vec<(usize, Vec<u8>)>, Reply<()>),
    Read(Vec<(usize, usize)>, Reply<Vec<Vec<u8>>>),
}

fn serve(device: &mut dyn Device, requests: Receiver<Request>) {
    for request in requests {
        match request {
            Request::Write(runs, reply) => {
                let result = runs
                    .iter()
                    .try_for_each(|(offset, data)| device.write(*offset, data));
                let _ = reply.send(result);
            }
            Request::Read(runs, reply) => {
                let result = runs
                    .iter()
                    .map(|&(offset, size)| {
                        let mut data = vec![0; size];
                        device.read(offset, &mut data).map(|()| data)
                    })
                    .collect();
                let _ = reply.send(result);
            }
        }
    }
}

/// `None` for an all-zero page, the raw page if compression saves no slot.
fn pack(page: &[u8]) -> Option<Vec<u8>> {
    if page.iter().all(|&b| b == 0) {
        return None;
    }
    let packed = lz4_flex::block::compress(page);
    Some(if packed.len() > PAGE - SLOT {
        page.to_vec()
    } else {
        packed
    })
}

fn unpack(stored: &[u8], out: &mut [u8]) -> Result<(), String> {
    if stored.len() == PAGE {
        out.copy_from_slice(stored);
        return Ok(());
    }
    match lz4_flex::block::decompress_into(stored, out) {
        Ok(PAGE) => Ok(()),
        _ => Err("GPU memory returned damaged compressed data".to_string()),
    }
}

pub struct Store {
    meta: Mutex<Meta>,
    stripes: Vec<RwLock<()>>,
    requests: Option<Sender<Request>>,
    owner: Option<JoinHandle<()>>,
    name: String,
    workers: usize,
}

impl Store {
    /// `open` runs on the GPU thread; `workers == 0` uses all cores.
    pub fn new<F>(open: F, pages: usize, workers: usize) -> Result<Self, String>
    where
        F: FnOnce() -> Result<Box<dyn Device>, String> + Send + 'static,
    {
        let (requests, incoming) = channel();
        let (report, opened) = channel();
        let owner = thread::Builder::new()
            .name("x3mem-gpu".to_string())
            .spawn(move || match open() {
                Ok(mut device) => {
                    let _ = report.send(Ok((device.name().to_string(), device.len())));
                    serve(device.as_mut(), incoming);
                }
                Err(e) => {
                    let _ = report.send(Err(e));
                }
            })
            .map_err(|e| e.to_string())?;
        let (name, capacity) = opened
            .recv()
            .map_err(|_| "GPU thread stopped while opening".to_string())??;
        let workers = match workers {
            0 => thread::available_parallelism().map_or(1, |n| n.get()),
            n => n,
        };
        Ok(Store {
            meta: Mutex::new(Meta {
                pages: vec![Page::Zero; pages],
                free: std::array::from_fn(|_| Vec::new()),
                next: 0,
                capacity,
            }),
            stripes: (0..STRIPES).map(|_| RwLock::new(())).collect(),
            requests: Some(requests),
            owner: Some(owner),
            name: name.to_string(),
            workers,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    fn meta(&self) -> MutexGuard<'_, Meta> {
        self.meta.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stripe numbers in ascending order, which is the locking order.
    fn stripes_for(first: usize, count: usize) -> Vec<usize> {
        let last = (first + count.max(1) - 1) / STRIPE_PAGES;
        let mut stripes: Vec<usize> = (first / STRIPE_PAGES..=last)
            .take(STRIPES)
            .map(|s| s % STRIPES)
            .collect();
        stripes.sort_unstable();
        stripes.dedup();
        stripes
    }

    fn check(&self, first: usize, bytes: usize) -> Result<usize, String> {
        let pages = self.meta().pages.len();
        let count = bytes / PAGE;
        if bytes % PAGE != 0 || first.checked_add(count).is_none_or(|end| end > pages) {
            return Err(format!(
                "bad request: page {first}, {bytes} bytes, store of {pages} pages"
            ));
        }
        Ok(count)
    }

    fn call<T>(&self, build: impl FnOnce(Reply<T>) -> Request) -> Result<T, String> {
        let stopped = || "GPU thread stopped".to_string();
        let (reply, answer) = channel();
        self.requests
            .as_ref()
            .ok_or_else(stopped)?
            .send(build(reply))
            .map_err(|_| stopped())?;
        answer.recv().map_err(|_| stopped())?
    }

    /// Pages per thread for a request of `count` pages.
    fn share(&self, count: usize) -> usize {
        count.div_ceil(self.workers).max(PAGES_PER_THREAD)
    }

    /// Store whole pages starting at page `first`.
    pub fn write(&self, first: usize, data: &[u8]) -> Result<(), String> {
        let count = self.check(first, data.len())?;
        if count == 0 {
            return Ok(());
        }
        let share = self.share(count);
        let packed: Vec<Option<Vec<u8>>> = if count <= share {
            data.chunks(PAGE).map(pack).collect()
        } else {
            thread::scope(|scope| {
                let jobs: Vec<_> = data
                    .chunks(share * PAGE)
                    .map(|part| scope.spawn(move || part.chunks(PAGE).map(pack).collect::<Vec<_>>()))
                    .collect();
                jobs.into_iter()
                    .flat_map(|job| job.join().expect("compression thread panicked"))
                    .collect()
            })
        };

        let _held: Vec<_> = Self::stripes_for(first, count)
            .into_iter()
            .map(|s| self.stripes[s].write().unwrap_or_else(|e| e.into_inner()))
            .collect();

        let mut placed: Vec<(usize, Vec<u8>)> = Vec::new();
        {
            let mut meta = self.meta();
            for index in first..first + count {
                meta.release(index);
            }
            for (i, stored) in packed.into_iter().enumerate() {
                let Some(stored) = stored else { continue };
                let len = stored.len();
                meta.pages[first + i] = match meta.allocate(len) {
                    Some(offset) => {
                        placed.push((offset, stored));
                        Page::Gpu { offset, len }
                    }
                    None => Page::Host {
                        data: stored.into(),
                    },
                };
            }
        }

        // Join adjacent slots into fewer, larger transfers.
        placed.sort_unstable_by_key(|p| p.0);
        let mut runs: Vec<(usize, Vec<u8>)> = Vec::new();
        for (offset, mut stored) in placed {
            stored.resize((class(stored.len()) + 1) * SLOT, 0);
            match runs.last_mut() {
                Some((start, run)) if *start + run.len() == offset => run.append(&mut stored),
                _ => runs.push((offset, stored)),
            }
        }
        if runs.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.call(|reply| Request::Write(runs, reply)) {
            // The GPU contents are unknown: drop these pages back to zero.
            let mut meta = self.meta();
            for index in first..first + count {
                meta.release(index);
            }
            return Err(e);
        }
        Ok(())
    }

    /// Load whole pages starting at page `first` into `out`.
    pub fn read(&self, first: usize, out: &mut [u8]) -> Result<(), String> {
        let count = self.check(first, out.len())?;
        if count == 0 {
            return Ok(());
        }
        let _held: Vec<_> = Self::stripes_for(first, count)
            .into_iter()
            .map(|s| self.stripes[s].read().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let entries: Vec<Page> = self.meta().pages[first..first + count].to_vec();

        let mut wanted: Vec<(usize, usize, usize)> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, page)| match *page {
                Page::Gpu { offset, len } => Some((offset, (class(len) + 1) * SLOT, i)),
                _ => None,
            })
            .collect();
        wanted.sort_unstable();
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut place = vec![(0, 0); count];
        for (offset, size, i) in wanted {
            match runs.last_mut() {
                Some((start, total)) if *start + *total == offset => *total += size,
                _ => runs.push((offset, size)),
            }
            place[i] = (runs.len() - 1, offset - runs[runs.len() - 1].0);
        }
        let data = if runs.is_empty() {
            Vec::new()
        } else {
            self.call(|reply| Request::Read(runs, reply))?
        };

        let restore = |page: &Page, (run, at): (usize, usize), out: &mut [u8]| match page {
            Page::Zero => {
                out.fill(0);
                Ok(())
            }
            Page::Gpu { len, .. } => unpack(&data[run][at..at + len], out),
            Page::Host { data } => unpack(data, out),
        };
        let share = self.share(count);
        if count <= share {
            for ((page, &at), out) in entries.iter().zip(&place).zip(out.chunks_mut(PAGE)) {
                restore(page, at, out)?;
            }
            return Ok(());
        }
        thread::scope(|scope| {
            let restore = &restore;
            let jobs: Vec<_> = entries
                .chunks(share)
                .zip(place.chunks(share))
                .zip(out.chunks_mut(share * PAGE))
                .map(|((pages, places), out)| {
                    scope.spawn(move || {
                        for ((page, &at), out) in pages.iter().zip(places).zip(out.chunks_mut(PAGE))
                        {
                            restore(page, at, out)?;
                        }
                        Ok::<(), String>(())
                    })
                })
                .collect();
            jobs.into_iter()
                .try_for_each(|job| job.join().expect("decompression thread panicked"))
        })
    }

    /// `write` for async callers, run on tokio's blocking pool.
    pub async fn write_async(self: Arc<Self>, first: usize, data: Vec<u8>) -> Result<(), String> {
        tokio::task::spawn_blocking(move || self.write(first, &data))
            .await
            .map_err(|e| e.to_string())?
    }

    /// `read` for async callers, run on tokio's blocking pool.
    pub async fn read_async(self: Arc<Self>, first: usize, bytes: usize) -> Result<Vec<u8>, String> {
        tokio::task::spawn_blocking(move || {
            let mut out = vec![0; bytes];
            self.read(first, &mut out).map(|()| out)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub fn usage(&self) -> Usage {
        let mut usage = Usage::default();
        for page in &self.meta().pages {
            match page {
                Page::Zero => usage.zero += 1,
                Page::Gpu { len, .. } => {
                    usage.gpu += 1;
                    usage.gpu_bytes += (class(*len) + 1) * SLOT;
                }
                Page::Host { data } => {
                    usage.host += 1;
                    usage.host_bytes += data.len();
                }
            }
        }
        usage
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram(Vec<u8>);

    impl Device for Ram {
        fn name(&self) -> &str {
            "RAM"
        }
        fn len(&self) -> usize {
            self.0.len()
        }
        fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
            self.0[offset..offset + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn read(&mut self, offset: usize, data: &mut [u8]) -> Result<(), String> {
            data.copy_from_slice(&self.0[offset..offset + data.len()]);
            Ok(())
        }
    }

    fn store(arena_pages: usize, logical_pages: usize) -> Store {
        Store::new(
            move || Ok(Box::new(Ram(vec![0; arena_pages * PAGE])) as Box<dyn Device>),
            logical_pages,
            4,
        )
        .unwrap()
    }

    /// Pages with a random prefix of varying length, so every size class occurs.
    fn content(seed: u64, pages: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut data = vec![0; pages * PAGE];
        for page in data.chunks_mut(PAGE) {
            let mut next = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            let random = [0, PAGE / 8, PAGE / 2, PAGE][(next() % 4) as usize];
            for byte in &mut page[..random] {
                *byte = next() as u8;
            }
        }
        data
    }

    fn check(store: &Store, first: usize, expected: &[u8]) {
        let mut out = vec![0xAA; expected.len()];
        store.read(first, &mut out).unwrap();
        assert!(out == expected, "pages from {first} differ");
    }

    #[test]
    fn rewrites_and_overflow_read_back_exactly() {
        let store = store(16, 64);
        let mut model = vec![0; 64 * PAGE];
        for round in 0..300 {
            let first = (round * 7) % 61;
            let data = content(round as u64, 4);
            store.write(first, &data).unwrap();
            model[first * PAGE..(first + 4) * PAGE].copy_from_slice(&data);
            check(&store, first, &data);
        }
        check(&store, 0, &model);
        assert!(store.usage().host > 0);
    }

    #[test]
    fn threads_share_one_store() {
        let store = store(200, 6 * 300);
        thread::scope(|scope| {
            for t in 0..6 {
                let store = &store;
                scope.spawn(move || {
                    for round in 0..20 {
                        let data = content((t * 100 + round) as u64, 300);
                        store.write(t * 300, &data).unwrap();
                        check(store, t * 300, &data);
                    }
                });
            }
        });
    }

    #[test]
    fn readers_never_see_half_written_requests() {
        let store = store(64, 512);
        let first = STRIPE_PAGES - 64;
        let versions: Vec<Vec<u8>> = (0..4).map(|v| content(v, 128)).collect();
        store.write(first, &versions[0]).unwrap();
        thread::scope(|scope| {
            for w in 0..2 {
                let (store, versions) = (&store, &versions);
                scope.spawn(move || {
                    for round in 0..100 {
                        store.write(first, &versions[(round + w) % 4]).unwrap();
                    }
                });
            }
            for _ in 0..3 {
                scope.spawn(|| {
                    let mut out = vec![0; 128 * PAGE];
                    for _ in 0..100 {
                        store.read(first, &mut out).unwrap();
                        assert!(versions.contains(&out), "torn read");
                    }
                });
            }
        });
    }

    #[test]
    fn async_tasks_read_back_exactly() {
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let store = Arc::new(store(100, 16 * 40));
        runtime.block_on(async {
            let tasks: Vec<_> = (0..16)
                .map(|t| {
                    let store = store.clone();
                    tokio::spawn(async move {
                        let data = content(t as u64, 40);
                        store
                            .clone()
                            .write_async(t * 40, data.clone())
                            .await
                            .unwrap();
                        let out = store.read_async(t * 40, data.len()).await.unwrap();
                        assert!(out == data);
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
        });
    }

    #[test]
    fn bad_requests_and_open_errors_are_reported() {
        let store = store(8, 8);
        assert!(store.write(0, &[0; 100]).is_err());
        assert!(store.write(8, &[0; PAGE]).is_err());
        assert!(store.read(usize::MAX, &mut [0; PAGE]).is_err());
        let failed = Store::new(|| Err("no GPU".into()), 8, 1);
        assert_eq!(failed.err().unwrap(), "no GPU");
    }
}
