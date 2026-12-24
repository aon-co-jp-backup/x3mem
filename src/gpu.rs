//! GPU memory access, loaded at run time: CUDA (NVIDIA) or OpenCL (Mali, Adreno, AMD, Intel).
//! Nothing is linked at build time, so the binary also starts on machines without a GPU.

use std::ffi::{c_char, c_void, CString};
use std::ptr::{null, null_mut};

#[cfg(unix)]
unsafe fn open_lib(name: &str) -> *mut c_void {
    let c = CString::new(name).unwrap();
    libc::dlopen(c.as_ptr(), libc::RTLD_NOW)
}
#[cfg(unix)]
unsafe fn find(lib: *mut c_void, name: &str) -> *mut c_void {
    let c = CString::new(name).unwrap();
    libc::dlsym(lib, c.as_ptr())
}

#[cfg(windows)]
extern "system" {
    fn LoadLibraryA(name: *const c_char) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
}
#[cfg(windows)]
unsafe fn open_lib(name: &str) -> *mut c_void {
    let c = CString::new(name).unwrap();
    LoadLibraryA(c.as_ptr())
}
#[cfg(windows)]
unsafe fn find(lib: *mut c_void, name: &str) -> *mut c_void {
    let c = CString::new(name).unwrap();
    GetProcAddress(lib, c.as_ptr())
}

fn load(names: &[&str]) -> Result<*mut c_void, String> {
    for n in names {
        let lib = unsafe { open_lib(n) };
        if !lib.is_null() {
            return Ok(lib);
        }
    }
    Err(format!("none of these libraries could be loaded: {names:?}"))
}

macro_rules! sym {
    ($lib:expr, $name:literal, $ty:ty) => {{
        let p = unsafe { find($lib, $name) };
        if p.is_null() {
            return Err(concat!("missing symbol ", $name).to_string());
        }
        unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
    }};
}

fn ok(code: i32, what: &str) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed (error {code})"))
    }
}

/// A fixed block of GPU memory.
pub trait Device {
    fn name(&self) -> &str;
    fn len(&self) -> usize;
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), String>;
    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), String>;
}

type CuCopyIn = unsafe extern "system" fn(u64, *const c_void, usize) -> i32;
type CuCopyOut = unsafe extern "system" fn(*mut c_void, u64, usize) -> i32;

struct Cuda {
    name: String,
    len: usize,
    base: u64,
    context: *mut c_void,
    to_device: CuCopyIn,
    to_host: CuCopyOut,
    free: unsafe extern "system" fn(u64) -> i32,
    destroy: unsafe extern "system" fn(*mut c_void) -> i32,
}

impl Cuda {
    fn new(len: usize) -> Result<Self, String> {
        let lib = load(&["nvcuda.dll", "libcuda.so.1", "/usr/lib/wsl/lib/libcuda.so.1"])?;
        let init = sym!(lib, "cuInit", unsafe extern "system" fn(u32) -> i32);
        let get = sym!(lib, "cuDeviceGet", unsafe extern "system" fn(*mut i32, i32) -> i32);
        let get_name = sym!(lib, "cuDeviceGetName", unsafe extern "system" fn(*mut c_char, i32, i32) -> i32);
        let create = sym!(lib, "cuCtxCreate_v2", unsafe extern "system" fn(*mut *mut c_void, u32, i32) -> i32);
        let alloc = sym!(lib, "cuMemAlloc_v2", unsafe extern "system" fn(*mut u64, usize) -> i32);
        let to_device = sym!(lib, "cuMemcpyHtoD_v2", CuCopyIn);
        let to_host = sym!(lib, "cuMemcpyDtoH_v2", CuCopyOut);
        let free = sym!(lib, "cuMemFree_v2", unsafe extern "system" fn(u64) -> i32);
        let destroy = sym!(lib, "cuCtxDestroy_v2", unsafe extern "system" fn(*mut c_void) -> i32);
        unsafe {
            ok(init(0), "cuInit")?;
            let mut dev = 0;
            ok(get(&mut dev, 0), "cuDeviceGet")?;
            let mut raw = [0u8; 128];
            ok(get_name(raw.as_mut_ptr().cast(), 127, dev), "cuDeviceGetName")?;
            let mut context = null_mut();
            ok(create(&mut context, 0, dev), "cuCtxCreate")?;
            let mut base = 0;
            if let Err(e) = ok(alloc(&mut base, len), "cuMemAlloc") {
                destroy(context);
                return Err(e);
            }
            Ok(Cuda { name: text(&raw), len, base, context, to_device, to_host, free, destroy })
        }
    }
}

impl Device for Cuda {
    fn name(&self) -> &str {
        &self.name
    }
    fn len(&self) -> usize {
        self.len
    }
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
        assert!(offset + data.len() <= self.len);
        let code = unsafe { (self.to_device)(self.base + offset as u64, data.as_ptr().cast(), data.len()) };
        ok(code, "cuMemcpyHtoD")
    }
    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), String> {
        assert!(offset + out.len() <= self.len);
        let code = unsafe { (self.to_host)(out.as_mut_ptr().cast(), self.base + offset as u64, out.len()) };
        ok(code, "cuMemcpyDtoH")
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        unsafe {
            (self.free)(self.base);
            (self.destroy)(self.context);
        }
    }
}

type Handle = *mut c_void;
type ClWrite = unsafe extern "system" fn(Handle, Handle, u32, usize, usize, *const c_void, u32, *const Handle, *mut Handle) -> i32;
type ClRead = unsafe extern "system" fn(Handle, Handle, u32, usize, usize, *mut c_void, u32, *const Handle, *mut Handle) -> i32;
type ClRelease = unsafe extern "system" fn(Handle) -> i32;

struct OpenCl {
    name: String,
    len: usize,
    context: Handle,
    queue: Handle,
    buffer: Handle,
    write: ClWrite,
    read: ClRead,
    release: [ClRelease; 3],
}

impl OpenCl {
    fn new(len: usize) -> Result<Self, String> {
        let lib = load(&[
            "OpenCL.dll",
            "libOpenCL.so",
            "libOpenCL.so.1",
            "/vendor/lib64/libOpenCL.so",
            "/system/vendor/lib64/libOpenCL.so",
        ])?;
        let platforms = sym!(lib, "clGetPlatformIDs", unsafe extern "system" fn(u32, *mut Handle, *mut u32) -> i32);
        let devices = sym!(lib, "clGetDeviceIDs", unsafe extern "system" fn(Handle, u64, u32, *mut Handle, *mut u32) -> i32);
        let info = sym!(lib, "clGetDeviceInfo", unsafe extern "system" fn(Handle, u32, usize, *mut c_void, *mut usize) -> i32);
        let new_context = sym!(lib, "clCreateContext", unsafe extern "system" fn(*const isize, u32, *const Handle, *const c_void, *mut c_void, *mut i32) -> Handle);
        let new_queue = sym!(lib, "clCreateCommandQueue", unsafe extern "system" fn(Handle, Handle, u64, *mut i32) -> Handle);
        let new_buffer = sym!(lib, "clCreateBuffer", unsafe extern "system" fn(Handle, u64, usize, *mut c_void, *mut i32) -> Handle);
        let write = sym!(lib, "clEnqueueWriteBuffer", ClWrite);
        let read = sym!(lib, "clEnqueueReadBuffer", ClRead);
        let release = [
            sym!(lib, "clReleaseMemObject", ClRelease),
            sym!(lib, "clReleaseCommandQueue", ClRelease),
            sym!(lib, "clReleaseContext", ClRelease),
        ];
        unsafe {
            let mut ids = [null_mut(); 8];
            let mut count = 0;
            ok(platforms(8, ids.as_mut_ptr(), &mut count), "clGetPlatformIDs")?;
            let device = ids[..(count as usize).min(8)]
                .iter()
                .find_map(|&p| {
                    let (mut d, mut n) = (null_mut(), 0);
                    (devices(p, 1 << 2, 1, &mut d, &mut n) == 0 && n > 0).then_some(d)
                })
                .ok_or("no OpenCL GPU found")?;
            let mut raw = [0u8; 128];
            ok(info(device, 0x102B, 127, raw.as_mut_ptr().cast(), null_mut()), "clGetDeviceInfo")?;
            let mut code = 0;
            let context = new_context(null(), 1, &device, null(), null_mut(), &mut code);
            ok(code, "clCreateContext")?;
            let queue = new_queue(context, device, 0, &mut code);
            ok(code, "clCreateCommandQueue")?;
            let buffer = new_buffer(context, 1, len, null_mut(), &mut code);
            ok(code, "clCreateBuffer")?;
            Ok(OpenCl { name: text(&raw), len, context, queue, buffer, write, read, release })
        }
    }
}

impl Device for OpenCl {
    fn name(&self) -> &str {
        &self.name
    }
    fn len(&self) -> usize {
        self.len
    }
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
        assert!(offset + data.len() <= self.len);
        let code = unsafe {
            (self.write)(self.queue, self.buffer, 1, offset, data.len(), data.as_ptr().cast(), 0, null(), null_mut())
        };
        ok(code, "clEnqueueWriteBuffer")
    }
    fn read(&mut self, offset: usize, out: &mut [u8]) -> Result<(), String> {
        assert!(offset + out.len() <= self.len);
        let code = unsafe {
            (self.read)(self.queue, self.buffer, 1, offset, out.len(), out.as_mut_ptr().cast(), 0, null(), null_mut())
        };
        ok(code, "clEnqueueReadBuffer")
    }
}

impl Drop for OpenCl {
    fn drop(&mut self) {
        unsafe {
            (self.release[0])(self.buffer);
            (self.release[1])(self.queue);
            (self.release[2])(self.context);
        }
    }
}

fn text(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// Allocates `len` bytes on the first GPU of the chosen backend.
pub fn open(backend: &str, len: usize) -> Result<Box<dyn Device>, String> {
    match backend {
        "cuda" => Ok(Box::new(Cuda::new(len)?)),
        "opencl" => Ok(Box::new(OpenCl::new(len)?)),
        "auto" => open("cuda", len).or_else(|_| open("opencl", len)),
        other => Err(format!("unknown backend: {other} (cuda, opencl or auto)")),
    }
}
