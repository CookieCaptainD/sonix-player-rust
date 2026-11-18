//! Libraries borrowed from the firmware at run time (`dlopen`), the way the C
//! player uses libsndfile, libfdk-aac and OpenSSL: not linked in, opened by
//! soname, every symbol looked up by name, and a missing one turns the whole
//! feature off rather than crashing.

use std::ffi::c_void;
#[cfg(unix)]
use std::ffi::CString;

/// An open library. Never closed: the C code keeps its handles for the life
/// of the process too, and the function pointers taken from it must stay valid.
pub struct DynLib {
    handle: *mut c_void,
    name: &'static str,
}

// The handle is only ever passed to dlsym, which is thread-safe.
unsafe impl Send for DynLib {}
unsafe impl Sync for DynLib {}

impl DynLib {
    /// Opens the first of `names` that loads (sonames: whichever point release
    /// the device carries answers). The error names the last failure.
    pub fn open(names: &[&'static str]) -> Result<DynLib, String> {
        let mut err = String::from("no name given");
        for &name in names {
            match open_one(name) {
                Ok(handle) => return Ok(DynLib { handle, name }),
                Err(e) => err = e,
            }
        }
        Err(err)
    }

    /// The name that loaded.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Looks `symbol` up as a value of type `T`, which must be an
    /// `unsafe extern "C" fn` pointer type.
    ///
    /// # Safety
    /// `T` must match the symbol's real signature.
    pub unsafe fn sym<T: Copy>(&self, symbol: &str) -> Result<T, String> {
        assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
        let p = sym_one(self.handle, symbol);
        if p.is_null() {
            return Err(format!("{} does not export {symbol}", self.name));
        }
        Ok(std::mem::transmute_copy::<*mut c_void, T>(&p))
    }
}

#[cfg(unix)]
fn open_one(name: &str) -> Result<*mut c_void, String> {
    let c = CString::new(name).map_err(|_| format!("bad name {name}"))?;
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if h.is_null() {
        let e = unsafe { libc::dlerror() };
        let msg = if e.is_null() {
            format!("{name}: not found")
        } else {
            unsafe { std::ffi::CStr::from_ptr(e) }.to_string_lossy().into_owned()
        };
        return Err(msg);
    }
    Ok(h)
}

#[cfg(unix)]
fn sym_one(handle: *mut c_void, symbol: &str) -> *mut c_void {
    match CString::new(symbol) {
        Ok(c) => unsafe { libc::dlsym(handle, c.as_ptr()) },
        Err(_) => std::ptr::null_mut(),
    }
}

#[cfg(not(unix))]
fn open_one(name: &str) -> Result<*mut c_void, String> {
    Err(format!("{name}: no dlopen on this platform"))
}

#[cfg(not(unix))]
fn sym_one(_handle: *mut c_void, _symbol: &str) -> *mut c_void {
    std::ptr::null_mut()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn opens_libc_and_finds_strlen() {
        let lib = DynLib::open(&["libnot-there.so.9", "libc.so.6"]).unwrap();
        assert_eq!(lib.name(), "libc.so.6");
        let strlen: unsafe extern "C" fn(*const std::ffi::c_char) -> usize = unsafe { lib.sym("strlen") }.unwrap();
        assert_eq!(unsafe { strlen(c"four".as_ptr()) }, 4);
        assert!(unsafe { lib.sym::<unsafe extern "C" fn()>("no_such_symbol_here") }.is_err());
        assert!(DynLib::open(&["libnot-there.so.9"]).is_err());
    }
}
