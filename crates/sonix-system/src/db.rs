//! `src/system/db`: a small safe face on the SQLite the C tree builds (only
//! what the ported modules use). Without SQLite (the Windows host) every open
//! fails, and the modules behave as with no card.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Row,
    Done,
    Error,
}

#[cfg(unix)]
mod imp {
    use super::Step;
    use sonix_ffi::sqlite::*;
    use std::ffi::{CStr, CString};

    pub struct Db(*mut sqlite3);
    // SQLite is built serialized-safe; one connection is used by one thread
    // at a time in every caller.
    unsafe impl Send for Db {}

    pub struct Stmt<'a> {
        raw: *mut sqlite3_stmt,
        _db: std::marker::PhantomData<&'a Db>,
    }

    impl Db {
        pub fn open(path: &str) -> Result<Db, String> {
            let c = CString::new(path).map_err(|_| "bad path".to_string())?;
            let mut raw = std::ptr::null_mut();
            let rc = unsafe { sqlite3_open(c.as_ptr(), &mut raw) };
            let db = Db(raw);
            if rc != SQLITE_OK {
                return Err(db.errmsg());
            }
            Ok(db)
        }

        pub fn open_readonly(path: &str) -> Result<Db, String> {
            let c = CString::new(path).map_err(|_| "bad path".to_string())?;
            let mut raw = std::ptr::null_mut();
            let rc = unsafe { sqlite3_open_v2(c.as_ptr(), &mut raw, SQLITE_OPEN_READONLY, std::ptr::null()) };
            let db = Db(raw);
            if rc != SQLITE_OK {
                return Err(db.errmsg());
            }
            Ok(db)
        }

        pub fn errmsg(&self) -> String {
            if self.0.is_null() {
                return "out of memory".into();
            }
            unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) }.to_string_lossy().into_owned()
        }

        pub fn exec(&self, sql: &str) -> Result<(), String> {
            let c = CString::new(sql).map_err(|_| "bad sql".to_string())?;
            let mut err: *mut std::ffi::c_char = std::ptr::null_mut();
            let rc = unsafe { sqlite3_exec(self.0, c.as_ptr(), None, std::ptr::null_mut(), &mut err) };
            if rc == SQLITE_OK {
                return Ok(());
            }
            let msg = if err.is_null() {
                "unknown error".to_string()
            } else {
                let m = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
                unsafe { sqlite3_free(err.cast()) };
                m
            };
            Err(msg)
        }

        pub fn prepare(&self, sql: &str) -> Option<Stmt<'_>> {
            let c = CString::new(sql).ok()?;
            let mut raw = std::ptr::null_mut();
            let rc = unsafe { sqlite3_prepare_v2(self.0, c.as_ptr(), -1, &mut raw, std::ptr::null_mut()) };
            (rc == SQLITE_OK && !raw.is_null()).then_some(Stmt { raw, _db: std::marker::PhantomData })
        }

        pub fn busy_timeout(&self, ms: i32) {
            unsafe { sqlite3_busy_timeout(self.0, ms) };
        }

        pub fn changes(&self) -> i32 {
            unsafe { sqlite3_changes(self.0) }
        }

        pub fn last_insert_rowid(&self) -> i64 {
            unsafe { sqlite3_last_insert_rowid(self.0) }
        }

        /// The primary result code of the last call on this connection.
        pub fn errcode(&self) -> i32 {
            unsafe { sqlite3_errcode(self.0) & 0xff }
        }

        /// A collation by name, comparing raw UTF-8 bytes.
        pub fn create_collation(&self, name: &str, cmp: fn(&[u8], &[u8]) -> std::cmp::Ordering) -> bool {
            unsafe extern "C" fn tramp(arg: *mut std::ffi::c_void, la: i32, a: *const std::ffi::c_void, lb: i32, b: *const std::ffi::c_void) -> i32 {
                let f: fn(&[u8], &[u8]) -> std::cmp::Ordering = std::mem::transmute(arg);
                let sa = if a.is_null() { &[][..] } else { std::slice::from_raw_parts(a as *const u8, la.max(0) as usize) };
                let sb = if b.is_null() { &[][..] } else { std::slice::from_raw_parts(b as *const u8, lb.max(0) as usize) };
                f(sa, sb) as i32
            }
            let Ok(c) = CString::new(name) else { return false };
            unsafe { sqlite3_create_collation_v2(self.0, c.as_ptr(), SQLITE_UTF8, cmp as *mut std::ffi::c_void, Some(tramp), None) == SQLITE_OK }
        }

        /// A deterministic scalar SQL function of `n_args` text arguments
        /// (NULL as None) returning text.
        pub fn create_function(&self, name: &str, n_args: i32, f: fn(&[Option<&[u8]>]) -> String) -> bool {
            unsafe extern "C" fn tramp(ctx: *mut std::ffi::c_void, argc: i32, argv: *mut *mut std::ffi::c_void) {
                let f: fn(&[Option<&[u8]>]) -> String = std::mem::transmute(sqlite3_user_data(ctx));
                let args: Vec<Option<&[u8]>> = (0..argc.max(0) as usize)
                    .map(|i| {
                        let v = *argv.add(i);
                        let p = sqlite3_value_text(v);
                        (!p.is_null()).then(|| std::slice::from_raw_parts(p, sqlite3_value_bytes(v).max(0) as usize))
                    })
                    .collect();
                let out = f(&args);
                sqlite3_result_text(ctx, out.as_ptr().cast(), out.len() as i32, SQLITE_TRANSIENT);
            }
            let Ok(c) = CString::new(name) else { return false };
            unsafe { sqlite3_create_function_v2(self.0, c.as_ptr(), n_args, SQLITE_UTF8 | SQLITE_DETERMINISTIC, f as *mut std::ffi::c_void, Some(tramp), None, None, None) == SQLITE_OK }
        }
    }

    /// A ceiling SQLite stays under by recycling instead of growing.
    pub fn soft_heap_limit(bytes: i64) {
        unsafe { sqlite3_soft_heap_limit64(bytes) };
    }

    /// Where SQLite spills sorts (sqlite3_temp_directory); None for the
    /// default. The string is leaked: SQLite keeps the bare pointer.
    pub fn set_temp_directory(dir: Option<&str>) {
        let p = dir.and_then(|d| CString::new(d).ok()).map_or(std::ptr::null_mut(), |c| c.into_raw());
        unsafe { *std::ptr::addr_of_mut!(sqlite3_temp_directory) = p };
    }

    impl Drop for Db {
        fn drop(&mut self) {
            unsafe { sqlite3_close(self.0) };
        }
    }

    impl Stmt<'_> {
        pub fn bind_int(&mut self, i: i32, v: i32) -> &mut Self {
            unsafe { sqlite3_bind_int(self.raw, i, v) };
            self
        }
        pub fn bind_i64(&mut self, i: i32, v: i64) -> &mut Self {
            unsafe { sqlite3_bind_int64(self.raw, i, v) };
            self
        }
        pub fn bind_double(&mut self, i: i32, v: f64) -> &mut Self {
            unsafe { sqlite3_bind_double(self.raw, i, v) };
            self
        }
        pub fn bind_null(&mut self, i: i32) -> &mut Self {
            unsafe { sqlite3_bind_null(self.raw, i) };
            self
        }
        pub fn bind_blob(&mut self, i: i32, v: &[u8]) -> &mut Self {
            unsafe {
                sqlite3_bind_blob(self.raw, i, v.as_ptr().cast(), v.len() as i32, SQLITE_TRANSIENT);
            }
            self
        }
        pub fn bind_text(&mut self, i: i32, v: &str) -> &mut Self {
            unsafe {
                sqlite3_bind_text(self.raw, i, v.as_ptr().cast(), v.len() as i32, SQLITE_TRANSIENT);
            }
            self
        }
        pub fn step(&mut self) -> Step {
            match unsafe { sqlite3_step(self.raw) } {
                SQLITE_ROW => Step::Row,
                SQLITE_DONE => Step::Done,
                _ => Step::Error,
            }
        }
        pub fn reset(&mut self) {
            unsafe { sqlite3_reset(self.raw) };
        }
        pub fn clear_bindings(&mut self) {
            unsafe { sqlite3_clear_bindings(self.raw) };
        }
        pub fn is_null(&self, col: i32) -> bool {
            unsafe { sqlite3_column_type(self.raw, col) == SQLITE_NULL }
        }
        /// NULL reads as None.
        pub fn text(&self, col: i32) -> Option<String> {
            let p = unsafe { sqlite3_column_text(self.raw, col) };
            if p.is_null() {
                return None;
            }
            let n = unsafe { sqlite3_column_bytes(self.raw, col) } as usize;
            let bytes = unsafe { std::slice::from_raw_parts(p, n) };
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        /// NULL reads as "".
        pub fn text_or_empty(&self, col: i32) -> String {
            self.text(col).unwrap_or_default()
        }
        pub fn int(&self, col: i32) -> i32 {
            unsafe { sqlite3_column_int(self.raw, col) }
        }
        pub fn i64(&self, col: i32) -> i64 {
            unsafe { sqlite3_column_int64(self.raw, col) }
        }
        pub fn double(&self, col: i32) -> f64 {
            unsafe { sqlite3_column_double(self.raw, col) }
        }
        pub fn column_count(&self) -> i32 {
            unsafe { sqlite3_column_count(self.raw) }
        }
        /// The SQLite storage class: 1 integer, 2 float, 3 text, 4 blob, 5 null.
        pub fn column_type(&self, col: i32) -> i32 {
            unsafe { sqlite3_column_type(self.raw, col) }
        }
        /// The column as bytes (text or blob), valid until the next step.
        pub fn blob(&self, col: i32) -> &[u8] {
            let p = unsafe { sqlite3_column_blob(self.raw, col) };
            let n = unsafe { sqlite3_column_bytes(self.raw, col) };
            if p.is_null() || n <= 0 {
                return &[];
            }
            unsafe { std::slice::from_raw_parts(p.cast(), n as usize) }
        }
    }

    impl Drop for Stmt<'_> {
        fn drop(&mut self) {
            unsafe { sqlite3_finalize(self.raw) };
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::Step;

    pub struct Db(());
    pub struct Stmt<'a>(std::marker::PhantomData<&'a ()>);

    impl Db {
        pub fn open(_: &str) -> Result<Db, String> {
            Err("SQLite is not built for this host".into())
        }
        pub fn open_readonly(_: &str) -> Result<Db, String> {
            Err("SQLite is not built for this host".into())
        }
        pub fn errmsg(&self) -> String {
            String::new()
        }
        pub fn exec(&self, _: &str) -> Result<(), String> {
            Err(String::new())
        }
        pub fn prepare(&self, _: &str) -> Option<Stmt<'_>> {
            None
        }
        pub fn busy_timeout(&self, _: i32) {}
        pub fn changes(&self) -> i32 {
            0
        }
        pub fn last_insert_rowid(&self) -> i64 {
            0
        }
        pub fn errcode(&self) -> i32 {
            0
        }
        pub fn create_collation(&self, _: &str, _: fn(&[u8], &[u8]) -> std::cmp::Ordering) -> bool {
            false
        }
        pub fn create_function(&self, _: &str, _: i32, _: fn(&[Option<&[u8]>]) -> String) -> bool {
            false
        }
    }

    pub fn soft_heap_limit(_: i64) {}
    pub fn set_temp_directory(_: Option<&str>) {}

    impl Stmt<'_> {
        pub fn bind_int(&mut self, _: i32, _: i32) -> &mut Self {
            self
        }
        pub fn bind_i64(&mut self, _: i32, _: i64) -> &mut Self {
            self
        }
        pub fn bind_double(&mut self, _: i32, _: f64) -> &mut Self {
            self
        }
        pub fn bind_null(&mut self, _: i32) -> &mut Self {
            self
        }
        pub fn bind_text(&mut self, _: i32, _: &str) -> &mut Self {
            self
        }
        pub fn bind_blob(&mut self, _: i32, _: &[u8]) -> &mut Self {
            self
        }
        pub fn step(&mut self) -> Step {
            Step::Error
        }
        pub fn reset(&mut self) {}
        pub fn clear_bindings(&mut self) {}
        pub fn is_null(&self, _: i32) -> bool {
            true
        }
        pub fn text(&self, _: i32) -> Option<String> {
            None
        }
        pub fn text_or_empty(&self, _: i32) -> String {
            String::new()
        }
        pub fn int(&self, _: i32) -> i32 {
            0
        }
        pub fn i64(&self, _: i32) -> i64 {
            0
        }
        pub fn double(&self, _: i32) -> f64 {
            0.0
        }
        pub fn column_count(&self) -> i32 {
            0
        }
        pub fn column_type(&self, _: i32) -> i32 {
            5
        }
        pub fn blob(&self, _: i32) -> &[u8] {
            &[]
        }
    }
}

pub use imp::{set_temp_directory, soft_heap_limit, Db, Stmt};

impl Db {
    /// Runs `sql`, logging a failure under `who`; whether it went.
    pub fn run(&self, who: &str, sql: &str) -> bool {
        match self.exec(sql) {
            Ok(()) => true,
            Err(e) => {
                crate::log_err!("{who}: {e}");
                false
            }
        }
    }

    /// Whether `table` has a column `name` (PRAGMA table_info).
    pub fn has_column(&self, table: &str, name: &str) -> bool {
        let Some(mut s) = self.prepare(&format!("PRAGMA table_info({table})")) else { return false };
        while s.step() == Step::Row {
            if s.text(1).as_deref() == Some(name) {
                return true;
            }
        }
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let db = Db::open(":memory:").unwrap();
        assert!(db.run("t", "CREATE TABLE T(id INTEGER PRIMARY KEY, name TEXT, f REAL)"));
        {
            let mut s = db.prepare("INSERT INTO T(id,name,f) VALUES(?,?,?)").unwrap();
            s.bind_i64(1, 16795090626).bind_text(2, "hÃ©llo").bind_double(3, 1.5);
            assert_eq!(s.step(), Step::Done);
        }
        assert!(db.has_column("T", "name"));
        assert!(!db.has_column("T", "nope"));
        let mut s = db.prepare("SELECT id,name,f,NULL FROM T").unwrap();
        assert_eq!(s.step(), Step::Row);
        assert_eq!((s.i64(0), s.text(1).as_deref(), s.double(2)), (16795090626, Some("hÃ©llo"), 1.5));
        assert_eq!(s.text(3), None);
        assert!(db.exec("NOT SQL").is_err());
    }
}
