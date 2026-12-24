use std::ffi::{c_char, c_int, c_void, CStr, CString};

#[repr(C)]
pub struct Handle {
    _private: [u8; 0],
}

#[repr(C)]
pub struct Event {
    pub id: c_int,
    pub error: c_int,
    pub userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct ClientMessage {
    pub num_args: c_int,
    pub args: *const *const c_char,
}

// Mirrors mpv_node; needed for commands that take named arguments
#[repr(C)]
pub union NodeValue {
    string: *const c_char,
    int: i64,
    list: *mut NodeList,
}

#[repr(C)]
pub struct Node {
    u: NodeValue,
    format: c_int,
}

#[repr(C)]
pub struct NodeList {
    num: c_int,
    values: *mut Node,
    keys: *mut *const c_char,
}

macro_rules! mpv_api {
    ($($name:ident / $pfn:ident ($($a:ident: $t:ty),*) $(-> $r:ty)?;)*) => {$(
        // Windows: mpv writes the function's address here before starting the plugin
        #[cfg(windows)]
        #[unsafe(no_mangle)]
        #[allow(non_upper_case_globals)]
        pub static $pfn: std::sync::atomic::AtomicPtr<c_void> =
            std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

        #[cfg(windows)]
        unsafe fn $name($($a: $t),*) $(-> $r)? {
            let p = $pfn.load(std::sync::atomic::Ordering::Relaxed);
            unsafe {
                let f: unsafe extern "C" fn($($t),*) $(-> $r)? = std::mem::transmute(p);
                f($($a),*)
            }
        }

        // Linux and macOS: resolved when mpv loads the plugin
        #[cfg(not(windows))]
        unsafe extern "C" {
            fn $name($($a: $t),*) $(-> $r)?;
        }
    )*};
}

mpv_api! {
    mpv_wait_event / pfn_mpv_wait_event(h: *mut Handle, timeout: f64) -> *mut Event;
    mpv_command / pfn_mpv_command(h: *mut Handle, args: *const *const c_char) -> c_int;
    mpv_get_property_string / pfn_mpv_get_property_string(h: *mut Handle, name: *const c_char) -> *mut c_char;
    mpv_set_property_string / pfn_mpv_set_property_string(h: *mut Handle, name: *const c_char, v: *const c_char) -> c_int;
    mpv_free / pfn_mpv_free(data: *mut c_void);
    mpv_command_node / pfn_mpv_command_node(h: *mut Handle, args: *mut Node, result: *mut Node) -> c_int;
}

#[derive(Clone, Copy)]
pub struct Mpv(pub *mut Handle);

impl Mpv {
    pub fn wait(&self, timeout: f64) -> &Event {
        unsafe { &*mpv_wait_event(self.0, timeout) }
    }

    pub fn command(&self, args: &[&str]) -> bool {
        let Ok(owned) = args.iter().map(|a| CString::new(*a)).collect::<Result<Vec<_>, _>>() else {
            return false;
        };
        let mut ptrs: Vec<_> = owned.iter().map(|a| a.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { mpv_command(self.0, ptrs.as_ptr()) >= 0 }
    }

    pub fn get(&self, name: &str) -> Option<String> {
        let name = CString::new(name).ok()?;
        unsafe {
            let p = mpv_get_property_string(self.0, name.as_ptr());
            if p.is_null() {
                return None;
            }
            let s = CStr::from_ptr(p).to_string_lossy().into_owned();
            mpv_free(p.cast());
            Some(s)
        }
    }

    pub fn set(&self, name: &str, value: &str) {
        let (Ok(n), Ok(v)) = (CString::new(name), CString::new(value)) else { return };
        unsafe { mpv_set_property_string(self.0, n.as_ptr(), v.as_ptr()) };
    }

    // Draw ASS text as a persistent overlay; empty text removes it
    pub fn overlay(&self, id: i64, ass: &str) {
        let Ok(data) = CString::new(ass) else { return };
        let format = if ass.is_empty() { c"none" } else { c"ass-events" };
        let string = |s: &CStr| Node { u: NodeValue { string: s.as_ptr() }, format: 1 };
        let mut keys = [c"name".as_ptr(), c"id".as_ptr(), c"format".as_ptr(), c"data".as_ptr()];
        let mut values = [
            string(c"osd-overlay"),
            Node { u: NodeValue { int: id }, format: 4 },
            string(format),
            string(&data),
        ];
        let mut list = NodeList { num: 4, values: values.as_mut_ptr(), keys: keys.as_mut_ptr() };
        let mut args = Node { u: NodeValue { list: &mut list }, format: 8 };
        unsafe { mpv_command_node(self.0, &mut args, std::ptr::null_mut()) };
    }
}
