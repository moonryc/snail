//! Opaque native objects. These APIs are internal: callers must admit source and
//! install the OS boundary before initializing an execution interpreter.
use super::Metadata;
use crate::error::{Error, ExitCode};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;

type Ptr = *mut c_void;
const ADAPTER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/python_adapter.dylib"));
unsafe extern "C" {
    fn dlopen(path: *const c_char, flags: c_int) -> Ptr;
    fn dlsym(handle: Ptr, symbol: *const c_char) -> Ptr;
    fn dlerror() -> *const c_char;
}
fn unsupported(message: impl Into<String>) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ExitCode::RuntimeUnavailable, message)
}
fn cstring(value: &str) -> Result<CString, Error> {
    CString::new(value)
        .map_err(|_| unsupported("Python value contains an invalid NUL in an adapter name"))
}
fn path_string(path: &Path) -> Result<CString, Error> {
    cstring(
        path.to_str()
            .ok_or_else(|| unavailable("Python runtime paths must be UTF-8"))?,
    )
}
macro_rules! api {
    ($($name:ident: $kind:ty),+ $(,)?) => {
        struct Api { $( $name: $kind, )+ }
        impl Api {
            unsafe fn load(handle: Ptr) -> Result<Self, Error> {
                Ok(Self { $( $name: {
                    // SAFETY: names and signatures are defined by the embedded C bridge.
                    let pointer = unsafe { dlsym(handle, concat!("sp_", stringify!($name), "\0").as_ptr().cast()) };
                    if pointer.is_null() { return Err(unavailable(concat!("native Python adapter symbol missing: ", stringify!($name)))); }
                    unsafe { std::mem::transmute::<Ptr, $kind>(pointer) }
                }, )+ })
            }
        }
    }
}
api! {
    create: unsafe extern "C" fn(*const c_char,*const c_char,*const c_char,*const c_char,*const c_char,*const *const c_char,usize,u64)->Ptr,
    error: unsafe extern "C" fn(Ptr)->*const c_char,
    settings: unsafe extern "C" fn(Ptr)->*const c_char,
    inc: unsafe extern "C" fn(Ptr), dec: unsafe extern "C" fn(Ptr),
    allow: unsafe extern "C" fn(Ptr,*const c_char)->c_int,
    graph: unsafe extern "C" fn(Ptr,*const c_char,*const c_char)->c_int,
    compile: unsafe extern "C" fn(Ptr,*const c_char,*const c_char)->c_int,
    seal: unsafe extern "C" fn(Ptr)->c_int,
    validate: unsafe extern "C" fn(Ptr)->c_int,
    timezone: unsafe extern "C" fn(Ptr,*const c_char)->c_int,
    before_invoke: unsafe extern "C" fn(Ptr)->c_int,
    invoke: unsafe extern "C" fn(Ptr,Ptr)->c_int,
    after_invoke: unsafe extern "C" fn(Ptr)->c_int,
    release_invocation: unsafe extern "C" fn(Ptr)->c_int,
    collect: unsafe extern "C" fn(Ptr)->c_int,
    elapsed_ns: unsafe extern "C" fn(Ptr)->u64,
    raised: unsafe extern "C" fn(Ptr)->c_int,
    result: unsafe extern "C" fn(Ptr)->Ptr,
    exception_name: unsafe extern "C" fn(Ptr)->*const c_char,
    kind: unsafe extern "C" fn(Ptr)->c_int,
    boolean: unsafe extern "C" fn(Ptr)->c_int,
    float: unsafe extern "C" fn(Ptr)->f64,
    string_bytes: unsafe extern "C" fn(Ptr)->Ptr,
    integer_bytes: unsafe extern "C" fn(Ptr)->Ptr,
    bytes_data: unsafe extern "C" fn(Ptr,*mut isize)->*const u8,
    length: unsafe extern "C" fn(Ptr)->isize,
    item: unsafe extern "C" fn(Ptr,isize)->Ptr,
    dict_next: unsafe extern "C" fn(Ptr,*mut isize,*mut Ptr,*mut Ptr)->c_int,
    set_next: unsafe extern "C" fn(Ptr,*mut isize,*mut Ptr)->c_int,
    none: unsafe extern "C" fn()->Ptr,
    new_bool: unsafe extern "C" fn(c_int)->Ptr,
    new_float: unsafe extern "C" fn(f64)->Ptr,
    new_int: unsafe extern "C" fn(*const c_char)->Ptr,
    new_text16: unsafe extern "C" fn(*const u16,isize)->Ptr,
    new_list: unsafe extern "C" fn(isize)->Ptr,
    new_tuple: unsafe extern "C" fn(isize)->Ptr,
    new_dict: unsafe extern "C" fn()->Ptr,
    set_item: unsafe extern "C" fn(Ptr,isize,Ptr)->c_int,
    dict_set: unsafe extern "C" fn(Ptr,Ptr,Ptr)->c_int,
}
/// Loading is separate from initialization so isolation can be installed between
/// loading trusted executable images and initializing source/package namespaces.
pub(crate) struct Loaded(Rc<Api>);
pub(crate) struct Native {
    api: Rc<Api>,
    state: NonNull<c_void>,
}
pub(crate) struct Object {
    api: Rc<Api>,
    pointer: NonNull<c_void>,
}
impl Clone for Object {
    fn clone(&self) -> Self {
        // SAFETY: every Object owns a live reference in this interpreter.
        unsafe {
            (self.api.inc)(self.pointer.as_ptr());
        }
        Self {
            api: self.api.clone(),
            pointer: self.pointer,
        }
    }
}
impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: the interpreter and executable images live until process exit.
        unsafe {
            (self.api.dec)(self.pointer.as_ptr());
        }
    }
}
pub(crate) fn extract(directory: &Path) -> Result<PathBuf, Error> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = directory.join("python_adapter.dylib");
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o700)
        .open(&path)
        .map_err(|e| Error::internal("create native Python adapter", e))?;
    file.write_all(ADAPTER)
        .and_then(|_| file.sync_all())
        .map_err(|e| Error::internal("write native Python adapter", e))?;
    Ok(path)
}
pub(crate) fn build_identity() -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{}:{:x}",
        env!("SNAIL_PYTHON_BUILD_VERSION"),
        Sha256::digest(ADAPTER)
    )
}
impl Loaded {
    pub(crate) fn open(metadata: &Metadata, adapter: &Path) -> Result<Self, Error> {
        metadata.validate_identity()?;
        Self::open_validated(metadata, adapter)
    }
    pub(crate) fn open_with_inventory(
        metadata: &Metadata,
        adapter: &Path,
        inventory: &super::isolation::Inventory,
    ) -> Result<Self, Error> {
        inventory.validate_metadata(metadata)?;
        Self::open_validated(metadata, adapter)
    }
    fn open_validated(metadata: &Metadata, adapter: &Path) -> Result<Self, Error> {
        let library = path_string(&metadata.library)?;
        // SAFETY: the explicitly selected, pinned runtime is user-trusted.
        let python = unsafe { dlopen(library.as_ptr(), 2 | 8) };
        if python.is_null() {
            return Err(load_error("cannot load selected shared libpython"));
        }
        let version = unsafe { dlsym(python, c"Py_GetVersion".as_ptr()) };
        if version.is_null() {
            return Err(unavailable(
                "selected library has no compatible CPython API",
            ));
        }
        let get_version =
            unsafe { std::mem::transmute::<Ptr, unsafe extern "C" fn() -> *const c_char>(version) };
        let value = unsafe { get_version() };
        if value.is_null() {
            return Err(unavailable("selected libpython version is unavailable"));
        }
        let value = unsafe { CStr::from_ptr(value) }.to_string_lossy();
        let suffix = value.strip_prefix(&metadata.version);
        if !suffix.is_some_and(|v| v.is_empty() || v.starts_with(' ') || v.starts_with('+')) {
            return Err(unavailable(
                "selected interpreter and shared libpython versions differ",
            ));
        }
        let path = path_string(adapter)?;
        let handle = unsafe { dlopen(path.as_ptr(), 2 | 4) };
        if handle.is_null() {
            return Err(load_error("cannot load native Python adapter"));
        }
        // Images are intentionally process-lifetime: interpreter callbacks retain
        // code addresses, so dlclose would invalidate live native functions.
        Ok(Self(Rc::new(unsafe { Api::load(handle)? })))
    }
    #[cfg(test)]
    pub(crate) fn initialize(self, metadata: &Metadata, seed: u64) -> Result<Native, Error> {
        self.initialize_with_paths(metadata, seed, &[])
    }
    pub(crate) fn initialize_with_paths(
        self,
        metadata: &Metadata,
        seed: u64,
        paths: &[PathBuf],
    ) -> Result<Native, Error> {
        if paths.len() > 32 {
            return Err(unsupported("Python search path exceeds 32 roots"));
        }
        let program = path_string(&metadata.selected)?;
        let home = path_string(&metadata.base_root)?;
        let stdlib = path_string(&metadata.stdlib)?;
        let prefix = path_string(&metadata.environment_root)?;
        let base_program = path_string(&metadata.resolved)?;
        let paths = paths
            .iter()
            .map(|path| path_string(path))
            .collect::<Result<Vec<_>, _>>()?;
        let pointers = paths.iter().map(|path| path.as_ptr()).collect::<Vec<_>>();
        let raw = unsafe {
            (self.0.create)(
                program.as_ptr(),
                home.as_ptr(),
                stdlib.as_ptr(),
                prefix.as_ptr(),
                base_program.as_ptr(),
                pointers.as_ptr(),
                pointers.len(),
                seed,
            )
        };
        let message = unsafe { (self.0.error)(raw) };
        let message = if message.is_null() {
            "adapter initialization failed".into()
        } else {
            unsafe { CStr::from_ptr(message) }.to_string_lossy()
        };
        if !message.is_empty() || raw.is_null() {
            return Err(unavailable(message.into_owned()));
        }
        Ok(Native {
            api: self.0,
            state: NonNull::new(raw).unwrap(),
        })
    }
}
fn load_error(context: &str) -> Error {
    let message = unsafe { dlerror() };
    if message.is_null() {
        return unavailable(context);
    }
    unavailable(format!(
        "{context}: {}",
        unsafe { CStr::from_ptr(message) }.to_string_lossy()
    ))
}
impl Native {
    fn check(&self, result: c_int) -> Result<(), Error> {
        if result != 0 {
            return Ok(());
        }
        let message = unsafe { (self.api.error)(self.state.as_ptr()) };
        Err(unsupported(if message.is_null() {
            "Python adapter failed".into()
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        }))
    }
    fn object(&self, raw: Ptr) -> Result<Object, Error> {
        Object::owned(self.api.clone(), raw)
    }
    pub(crate) fn settings(&self) -> Result<super::RuntimeSettings, Error> {
        let raw = unsafe { (self.api.settings)(self.state.as_ptr()) };
        if raw.is_null() {
            self.check(0)?;
            return Err(unsupported("Python interpreter settings unavailable"));
        }
        let bytes = unsafe { CStr::from_ptr(raw) }.to_bytes();
        let value: super::RuntimeSettings = serde_json::from_slice(bytes)
            .map_err(|error| Error::internal("decode Python interpreter settings", error))?;
        value.validate()?;
        Ok(value)
    }
    pub(crate) fn allow(&self, name: &str) -> Result<(), Error> {
        let name = cstring(name)?;
        self.check(unsafe { (self.api.allow)(self.state.as_ptr(), name.as_ptr()) })
    }
    pub(crate) fn graph(&self, modules: &[String], stdlib: &[String]) -> Result<(), Error> {
        fn names(values: &[String]) -> Result<CString, Error> {
            if values.len() > 4096
                || values.iter().any(|name| {
                    name.is_empty() || name.len() > 1024 || name.contains(['\n', '\r', '\0'])
                })
            {
                return Err(unsupported("invalid native Python graph names"));
            }
            cstring(&values.join("\n"))
        }
        let modules = names(modules)?;
        let stdlib = names(stdlib)?;
        self.check(unsafe {
            (self.api.graph)(self.state.as_ptr(), modules.as_ptr(), stdlib.as_ptr())
        })
    }
    pub(crate) fn compile(&self, code: &str, entry: &str) -> Result<(), Error> {
        let code = cstring(code)?;
        let entry = cstring(entry)?;
        self.check(unsafe {
            (self.api.compile)(self.state.as_ptr(), code.as_ptr(), entry.as_ptr())
        })
    }
    pub(crate) fn seal(&self) -> Result<(), Error> {
        self.check(unsafe { (self.api.seal)(self.state.as_ptr()) })
    }
    pub(crate) fn validate(&self) -> Result<(), Error> {
        self.check(unsafe { (self.api.validate)(self.state.as_ptr()) })
    }
    pub(crate) fn collect(&self) -> Result<(), Error> {
        self.check(unsafe { (self.api.collect)(self.state.as_ptr()) })
    }
    pub(crate) fn timezone(&self, zone: &str) -> Result<(), Error> {
        let zone = cstring(zone)?;
        self.check(unsafe { (self.api.timezone)(self.state.as_ptr(), zone.as_ptr()) })
    }
    pub(crate) fn invoke(&self, args: &Object) -> Result<Invocation, Error> {
        // Trusted phase accounting never uses the adapter's body-clock value.
        let before = std::time::Instant::now();
        self.check(unsafe { (self.api.before_invoke)(self.state.as_ptr()) })?;
        let before_duration = before.elapsed();
        self.check(unsafe { (self.api.invoke)(self.state.as_ptr(), args.pointer.as_ptr()) })?;
        let after = std::time::Instant::now();
        self.check(unsafe { (self.api.after_invoke)(self.state.as_ptr()) })?;
        let elapsed_ns = unsafe { (self.api.elapsed_ns)(self.state.as_ptr()) };
        let raised = unsafe { (self.api.raised)(self.state.as_ptr()) } != 0;
        let exception = if raised {
            let name = unsafe { (self.api.exception_name)(self.state.as_ptr()) };
            if name.is_null() {
                return Err(unsupported("Python exception identity missing"));
            }
            Some(format!(
                "builtins.{}",
                unsafe { CStr::from_ptr(name) }.to_string_lossy()
            ))
        } else {
            None
        };
        let value = self.object(unsafe { (self.api.result)(self.state.as_ptr()) })?;
        let guards_ns = (before_duration + after.elapsed())
            .as_nanos()
            .try_into()
            .map_err(|_| unsupported("trusted guard interval overflow"))?;
        Ok(Invocation {
            elapsed_ns,
            guards_ns,
            exception,
            value,
        })
    }
    pub(crate) fn release_invocation(&self) -> Result<(), Error> {
        self.check(unsafe { (self.api.release_invocation)(self.state.as_ptr()) })
    }
    pub(crate) fn none(&self) -> Result<Object, Error> {
        self.object(unsafe { (self.api.none)() })
    }
    pub(crate) fn boolean(&self, value: bool) -> Result<Object, Error> {
        self.object(unsafe { (self.api.new_bool)(i32::from(value)) })
    }
    pub(crate) fn float(&self, value: f64) -> Result<Object, Error> {
        self.object(unsafe { (self.api.new_float)(value) })
    }
    pub(crate) fn integer(&self, value: &str) -> Result<Object, Error> {
        let value = cstring(value)?;
        self.object(unsafe { (self.api.new_int)(value.as_ptr()) })
    }
    pub(crate) fn string(&self, value: &str) -> Result<Object, Error> {
        self.text16(&value.encode_utf16().collect::<Vec<_>>())
    }
    pub(crate) fn text16(&self, value: &[u16]) -> Result<Object, Error> {
        let length =
            isize::try_from(value.len()).map_err(|_| unsupported("Python string limit"))?;
        self.object(unsafe { (self.api.new_text16)(value.as_ptr(), length) })
    }
    pub(crate) fn list(&self, values: &[Object]) -> Result<Object, Error> {
        self.sequence(values, false)
    }
    pub(crate) fn tuple(&self, values: &[Object]) -> Result<Object, Error> {
        self.sequence(values, true)
    }
    fn sequence(&self, values: &[Object], tuple: bool) -> Result<Object, Error> {
        let length =
            isize::try_from(values.len()).map_err(|_| unsupported("Python sequence limit"))?;
        let object = self.object(unsafe {
            if tuple {
                (self.api.new_tuple)(length)
            } else {
                (self.api.new_list)(length)
            }
        })?;
        for (i, value) in values.iter().enumerate() {
            if unsafe {
                (self.api.set_item)(object.pointer.as_ptr(), i as isize, value.pointer.as_ptr())
            } != 0
            {
                return Err(unsupported("cannot materialize Python sequence"));
            }
        }
        Ok(object)
    }
    pub(crate) fn dictionary(&self, values: &[(Object, Object)]) -> Result<Object, Error> {
        let object = self.object(unsafe { (self.api.new_dict)() })?;
        for (key, value) in values {
            if unsafe {
                (self.api.dict_set)(
                    object.pointer.as_ptr(),
                    key.pointer.as_ptr(),
                    value.pointer.as_ptr(),
                )
            } != 0
            {
                return Err(unsupported("cannot materialize Python dictionary"));
            }
        }
        Ok(object)
    }
}
pub(crate) struct Invocation {
    pub elapsed_ns: u64,
    pub guards_ns: u64,
    pub exception: Option<String>,
    pub value: Object,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    None,
    Bool,
    Int,
    Float,
    String,
    List,
    Tuple,
    Dict,
    Set,
    FrozenSet,
}
impl Object {
    fn owned(api: Rc<Api>, pointer: Ptr) -> Result<Self, Error> {
        Ok(Self {
            api,
            pointer: NonNull::new(pointer)
                .ok_or_else(|| unsupported("Python allocation or adapter resource limit"))?,
        })
    }
    fn borrowed(&self, pointer: Ptr) -> Result<Self, Error> {
        if pointer.is_null() {
            return Err(unsupported("invalid native Python value"));
        }
        unsafe {
            (self.api.inc)(pointer);
        }
        Self::owned(self.api.clone(), pointer)
    }
    pub(crate) fn identity(&self) -> usize {
        self.pointer.as_ptr() as usize
    }
    pub(crate) fn kind(&self) -> Result<Kind, Error> {
        Ok(match unsafe { (self.api.kind)(self.pointer.as_ptr()) } {
            1 => Kind::None,
            2 => Kind::Bool,
            3 => Kind::Int,
            4 => Kind::Float,
            5 => Kind::String,
            6 => Kind::List,
            7 => Kind::Tuple,
            8 => Kind::Dict,
            9 => Kind::Set,
            10 => Kind::FrozenSet,
            _ => {
                return Err(unsupported(
                    "Python value must have an exact supported builtin type",
                ));
            }
        })
    }
    pub(crate) fn boolean(&self) -> bool {
        (unsafe { (self.api.boolean)(self.pointer.as_ptr()) }) != 0
    }
    pub(crate) fn float(&self) -> f64 {
        unsafe { (self.api.float)(self.pointer.as_ptr()) }
    }
    pub(crate) fn scalar_bytes(&self) -> Result<Vec<u8>, Error> {
        let raw = unsafe {
            match self.kind()? {
                Kind::Int => (self.api.integer_bytes)(self.pointer.as_ptr()),
                Kind::String => (self.api.string_bytes)(self.pointer.as_ptr()),
                _ => return Err(unsupported("invalid Python scalar encoding")),
            }
        };
        let object = Self::owned(self.api.clone(), raw)?;
        let mut length = 0;
        let data = unsafe { (self.api.bytes_data)(object.pointer.as_ptr(), &mut length) };
        if data.is_null() || !(0..=8 * 1024 * 1024).contains(&length) {
            return Err(unsupported("Python scalar encoding exceeds 8 MiB"));
        }
        Ok(unsafe { std::slice::from_raw_parts(data, length as usize) }.to_vec())
    }
    pub(crate) fn len(&self) -> Result<usize, Error> {
        usize::try_from(unsafe { (self.api.length)(self.pointer.as_ptr()) })
            .map_err(|_| unsupported("invalid Python container"))
    }
    pub(crate) fn item(&self, index: usize) -> Result<Self, Error> {
        if !matches!(self.kind()?, Kind::List | Kind::Tuple) || index >= self.len()? {
            return Err(unsupported("invalid Python sequence index"));
        }
        Self::owned(self.api.clone(), unsafe {
            (self.api.item)(self.pointer.as_ptr(), index as isize)
        })
    }
    pub(crate) fn entries(&self) -> Result<Vec<(Self, Self)>, Error> {
        if self.kind()? != Kind::Dict {
            return Err(unsupported("invalid Python dictionary"));
        }
        let mut position = 0;
        let (mut key, mut value) = (std::ptr::null_mut(), std::ptr::null_mut());
        let mut result = Vec::new();
        while unsafe {
            (self.api.dict_next)(self.pointer.as_ptr(), &mut position, &mut key, &mut value)
        } != 0
        {
            if result.len() >= 1_000_000 {
                return Err(unsupported("Python dictionary encoding limit"));
            }
            result.push((self.borrowed(key)?, self.borrowed(value)?));
        }
        Ok(result)
    }
    pub(crate) fn elements(&self) -> Result<Vec<Self>, Error> {
        if !matches!(self.kind()?, Kind::Set | Kind::FrozenSet) {
            return Err(unsupported("invalid Python set"));
        }
        let mut position = 0;
        let mut value = std::ptr::null_mut();
        let mut result = Vec::new();
        while unsafe { (self.api.set_next)(self.pointer.as_ptr(), &mut position, &mut value) } != 0
        {
            if result.len() >= 1_000_000 {
                return Err(unsupported("Python set encoding limit"));
            }
            result.push(self.borrowed(value)?);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::python::canonical::{CheckPhase, Prepared};
    use std::process::Command;

    fn numbers(native: &Native) -> Object {
        native
            .list(&[
                native.integer("1").unwrap(),
                native.integer("3").unwrap(),
                native.integer("2").unwrap(),
            ])
            .unwrap()
    }
    fn module_attribute(native: &Native, metadata: &Metadata, module: &str, name: &str) -> Object {
        let library = path_string(&metadata.library).unwrap();
        let library = unsafe { dlopen(library.as_ptr(), 2 | 8) };
        assert!(!library.is_null());
        macro_rules! symbol {
            ($name:literal,$kind:ty) => {{
                let pointer = unsafe { dlsym(library, concat!($name, "\0").as_ptr().cast()) };
                assert!(!pointer.is_null());
                unsafe { std::mem::transmute::<Ptr, $kind>(pointer) }
            }};
        }
        let modules = symbol!("PyImport_GetModuleDict", unsafe extern "C" fn() -> Ptr);
        let item = symbol!(
            "PyDict_GetItemString",
            unsafe extern "C" fn(Ptr, *const c_char) -> Ptr
        );
        let attribute = symbol!(
            "PyObject_GetAttrString",
            unsafe extern "C" fn(Ptr, *const c_char) -> Ptr
        );
        let module = cstring(module).unwrap();
        let name = cstring(name).unwrap();
        let module = unsafe { item(modules(), module.as_ptr()) };
        assert!(!module.is_null());
        native
            .object(unsafe { attribute(module, name.as_ptr()) })
            .unwrap()
    }
    #[test]
    fn native_bridge_contracts() {
        let mode = std::env::var("SNAIL_NATIVE_TEST_CASE").ok();
        if mode.is_none() {
            for case in [
                "values",
                "mutation",
                "alias",
                "deferred",
                "state",
                "hooks",
                "limits",
                "exception_identity",
                "trace_state",
                "profile_state",
                "monitoring_state",
                "isolation",
                "timezone",
                "prefix",
            ] {
                let directory = tempfile::tempdir().unwrap();
                let result = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "python::native::tests::native_bridge_contracts",
                        "--nocapture",
                    ])
                    .env("SNAIL_NATIVE_TEST_CASE", case)
                    .env("SNAIL_NATIVE_TEST_DIRECTORY", directory.path())
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{case}: {}{}",
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
            }
            return;
        }
        let mode = mode.unwrap();
        let interpreter = std::env::var_os("SNAIL_TEST_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| "python3.12".into());
        let mut metadata = Metadata::discover(&interpreter, Path::new(".")).unwrap();
        let directory = std::env::var_os("SNAIL_NATIVE_TEST_DIRECTORY").map(PathBuf::from);
        let owned = if directory.is_none() {
            Some(tempfile::tempdir().unwrap())
        } else {
            None
        };
        let directory = directory
            .as_deref()
            .unwrap_or_else(|| owned.as_ref().unwrap().path());
        assert!(
            mode != "isolation" || owned.is_none(),
            "isolated fixture needs a parent-owned directory"
        );
        if mode == "prefix" {
            use std::os::unix::fs::symlink;
            let root = directory.join("environment");
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let selected = bin.join("python");
            symlink(&metadata.resolved, &selected).unwrap();
            std::fs::write(
                root.join("pyvenv.cfg"),
                format!(
                    "home = {}\ninclude-system-site-packages = false\n",
                    metadata.resolved.parent().unwrap().display()
                ),
            )
            .unwrap();
            metadata = Metadata::discover(&selected, &root).unwrap();
        }
        let path = extract(directory).unwrap();
        let loaded = Loaded::open(&metadata, &path).unwrap();
        if mode == "isolation" {
            let inventory = crate::python::isolation::Inventory::runtime(&metadata).unwrap();
            inventory.validate().unwrap();
            crate::python::isolation::install(&inventory.profile(&path), 8).unwrap();
        }
        let native = loaded.initialize(&metadata, 7).unwrap();
        let source = match mode.as_str() {
            "values" => {
                "def f(xs):\n    return (True,1,1.0,-0.0,float('nan'),float('inf'),10**200,'\\ud800',{'a':xs,1:2},set([3,1,2]),frozenset([2,1]))\n"
            }
            "mutation" => "def f(xs):\n    xs.reverse()\n    return xs\n",
            "alias" | "trace_state" | "profile_state" | "monitoring_state" | "timezone"
            | "prefix" => "def f(xs):\n    return xs\n",
            "isolation" => {
                "def f(xs):\n    import math\n    import unicodedata\n    return (sorted(xs),math.sqrt(4),unicodedata.normalize('NFC','e\\u0301'))\n"
            }
            "deferred" => {
                "def f(xs,old=[1,3,2]):\n    if xs is None:\n        return old\n    if xs == ['trigger']:\n        class Cleanup:\n            def __del__(self):\n                old.reverse()\n        item=Cleanup()\n        item.cycle=item\n    return sorted(xs)\n"
            }
            "state" => {
                "def f(xs):\n    import sys\n    sys.setrecursionlimit(sys.getrecursionlimit()-1)\n    return xs\n"
            }
            "hooks" => "def f(xs):\n    import sys\n    sys.setprofile(None)\n    return xs\n",
            "limits" => "def f(xs):\n    raise RecursionError('bounded failure')\n",
            "exception_identity" => {
                "def f(xs):\n    class Meta(Exception.__class__):\n        def __hash__(self):\n            xs.reverse()\n            return 0\n    class ValueError(Exception,metaclass=Meta):\n        pass\n    ValueError.__module__='builtins'\n    ValueError.__qualname__='ValueError'\n    error=ValueError('same')\n    xs[:]=[1,3,2]\n    raise error\n"
            }
            _ => unreachable!(),
        };
        if mode == "isolation" {
            for name in [
                "math",
                "_bisect",
                "_heapq",
                "_struct",
                "_json",
                "unicodedata",
            ] {
                native.allow(name).unwrap();
                native.graph(&[name.to_string()], &[]).unwrap();
            }
        }
        if matches!(mode.as_str(), "state" | "hooks") {
            native.allow("sys").unwrap();
            native.graph(&["sys".into()], &[]).unwrap();
        }
        if mode == "timezone" {
            native.timezone("UTC").unwrap();
        }
        native.compile(source, "f").unwrap();
        native.seal().unwrap();
        if mode == "timezone" {
            for (zone, expected) in [("America/New_York", 18000), ("UTC", 0)] {
                native.timezone(zone).unwrap();
                assert_eq!(std::env::var("TZ").unwrap(), zone);
                assert_eq!(
                    module_attribute(&native, &metadata, "time", "timezone")
                        .scalar_bytes()
                        .unwrap(),
                    native
                        .integer(&expected.to_string())
                        .unwrap()
                        .scalar_bytes()
                        .unwrap()
                );
                native.validate().unwrap();
            }
            return;
        }
        if mode == "prefix" {
            for (field, path) in [
                ("prefix", &metadata.environment_root),
                ("exec_prefix", &metadata.environment_root),
                ("base_prefix", &metadata.base_root),
                ("base_exec_prefix", &metadata.base_root),
                ("executable", &metadata.selected),
                ("_base_executable", &metadata.resolved),
            ] {
                assert_eq!(
                    module_attribute(&native, &metadata, "sys", field)
                        .scalar_bytes()
                        .unwrap(),
                    native
                        .string(path.to_str().unwrap())
                        .unwrap()
                        .scalar_bytes()
                        .unwrap(),
                    "{field}"
                );
            }
            native.validate().unwrap();
            return;
        }
        if mode == "monitoring_state" {
            let settings = native.settings().unwrap();
            assert!(settings.monitoring_active_tool_ids.is_empty());
            assert_eq!(settings.monitoring_events, [0; 6]);
            let monitoring = module_attribute(&native, &metadata, "sys", "monitoring");
            let path = path_string(&metadata.library).unwrap();
            let library = unsafe { dlopen(path.as_ptr(), 2 | 8) };
            let pointer = unsafe { dlsym(library, c"PyObject_CallMethod".as_ptr()) };
            assert!(!pointer.is_null());
            let call = unsafe {
                std::mem::transmute::<
                    Ptr,
                    unsafe extern "C" fn(Ptr, *const c_char, *const c_char, ...) -> Ptr,
                >(pointer)
            };
            // A trusted fixture reserves an otherwise idle tool; it installs no callback.
            let result = unsafe {
                call(
                    monitoring.pointer.as_ptr(),
                    c"use_tool_id".as_ptr(),
                    c"is".as_ptr(),
                    2 as c_int,
                    c"state contract".as_ptr(),
                )
            };
            assert!(!result.is_null());
            assert!(
                native
                    .validate()
                    .unwrap_err()
                    .message
                    .contains("monitoring")
            );
            return;
        }
        if matches!(mode.as_str(), "trace_state" | "profile_state") {
            unsafe extern "C" fn callback(_: Ptr, _: Ptr, _: c_int, _: Ptr) -> c_int {
                0
            }
            let path = path_string(&metadata.library).unwrap();
            let library = unsafe { dlopen(path.as_ptr(), 2 | 8) };
            let name = if mode == "trace_state" {
                c"PyEval_SetTrace"
            } else {
                c"PyEval_SetProfile"
            };
            let pointer = unsafe { dlsym(library, name.as_ptr()) };
            assert!(!pointer.is_null());
            let setter = unsafe {
                std::mem::transmute::<
                    Ptr,
                    unsafe extern "C" fn(
                        Option<unsafe extern "C" fn(Ptr, Ptr, c_int, Ptr) -> c_int>,
                        Ptr,
                    ),
                >(pointer)
            };
            let object = native.none().unwrap();
            unsafe {
                setter(Some(callback), object.pointer.as_ptr());
            }
            assert!(
                native
                    .validate()
                    .err()
                    .unwrap()
                    .message
                    .contains("state changed")
            );
            return;
        }
        if matches!(
            mode.as_str(),
            "state" | "hooks" | "limits" | "exception_identity"
        ) {
            let args = native.tuple(&[numbers(&native)]).unwrap();
            let message = native.invoke(&args).err().unwrap().message;
            if mode == "exception_identity" {
                assert_eq!(
                    args.item(0)
                        .unwrap()
                        .item(0)
                        .unwrap()
                        .scalar_bytes()
                        .unwrap(),
                    vec![1],
                    "exception identity validation must not call user hashing"
                );
            }
            assert!(
                message.contains(match mode.as_str() {
                    "state" => "state changed",
                    "hooks" => "setprofile",
                    "exception_identity" => "exception class identity",
                    _ => "resource limit",
                }),
                "{message}"
            );
            return;
        }
        if mode == "deferred" {
            // Admission rejects this fixture. The private guard is exercised
            // independently, including an earlier graph absent from the last call.
            let saved = native
                .invoke(&native.tuple(&[native.none().unwrap()]).unwrap())
                .unwrap()
                .value;
            let first = Prepared::new(native.tuple(&[saved]).unwrap()).unwrap();
            let result = native.invoke(&first.args).unwrap();
            let (_, retained) = first.complete(&result).unwrap();
            let mut phase = CheckPhase::default();
            phase.retain(retained);
            let last = Prepared::new(
                native
                    .tuple(&[native.list(&[native.string("trigger").unwrap()]).unwrap()])
                    .unwrap(),
            )
            .unwrap();
            let result = native.invoke(&last.args).unwrap();
            let (_, retained) = last.complete(&result).unwrap();
            phase.retain(retained);
            let error = phase.finish(&native).err().unwrap();
            assert!(
                error.message.contains("deferred argument mutation"),
                "{}",
                error.message
            );
            return;
        }
        if mode == "values" {
            native.timezone("America/New_York").unwrap();
            native.timezone("UTC").unwrap();
            use crate::python::inputs::Literal;
            let literal = Literal::Object(vec![
                ("z".into(), Literal::Integer("1".into())),
                ("a".into(), Literal::Float(1.0_f64.to_bits())),
                ("absent".into(), Literal::Undefined),
                ("nil".into(), Literal::Null),
            ]);
            let value = literal.materialize(&native).unwrap();
            let fields = value.entries().unwrap();
            assert_eq!(
                fields
                    .iter()
                    .map(|(key, _)| String::from_utf8(key.scalar_bytes().unwrap()).unwrap())
                    .collect::<Vec<_>>(),
                ["z", "a", "nil"]
            );
            assert_eq!(
                fields
                    .iter()
                    .map(|(_, value)| value.kind().unwrap())
                    .collect::<Vec<_>>(),
                [Kind::Int, Kind::Float, Kind::None]
            );
            let text = native.text16(&[0xd800, 0x61, 0xd83d, 0xde00]).unwrap();
            assert_eq!(
                text.scalar_bytes().unwrap(),
                vec![0xed, 0xa0, 0x80, 0x61, 0xf0, 0x9f, 0x98, 0x80]
            );
            let hash = |value| {
                let input = Prepared::new(native.tuple(&[]).unwrap()).unwrap();
                let invocation = Invocation {
                    elapsed_ns: 1,
                    guards_ns: 0,
                    exception: None,
                    value,
                };
                input.complete(&invocation).unwrap().0.outcome
            };
            assert_ne!(
                hash(native.boolean(true).unwrap()),
                hash(native.integer("1").unwrap())
            );
            assert_ne!(
                hash(native.integer("1").unwrap()),
                hash(native.float(1.0).unwrap())
            );
            assert_ne!(
                hash(native.float(-0.0).unwrap()),
                hash(native.float(0.0).unwrap())
            );
            assert_ne!(
                hash(native.integer("9007199254740992").unwrap()),
                hash(native.integer("9007199254740993").unwrap())
            );
            assert_eq!(
                hash(native.float(f64::NAN).unwrap()),
                hash(native.float(f64::from_bits(0x7ff8_0000_0000_0001)).unwrap())
            );
            let a = (native.string("a").unwrap(), native.integer("1").unwrap());
            let b = (native.string("b").unwrap(), native.integer("2").unwrap());
            assert_ne!(
                hash(native.dictionary(&[a.clone(), b.clone()]).unwrap()),
                hash(native.dictionary(&[b, a]).unwrap())
            );
            assert!(build_identity().starts_with("3.12."));
        }
        let mut phase = CheckPhase::default();
        let mut previous = None;
        for _ in 0..2 {
            let args = native.tuple(&[numbers(&native)]).unwrap();
            let prepared = Prepared::new(args.clone()).unwrap();
            let result = native.invoke(&args).unwrap();
            assert!(result.elapsed_ns > 0);
            if mode == "alias" {
                assert_eq!(result.value.identity(), args.item(0).unwrap().identity());
                let original = Prepared::new(args.clone()).unwrap();
                let (hashes, _) = original.complete(&result).unwrap();
                let copied = numbers(&native);
                let alternative = Invocation {
                    elapsed_ns: 1,
                    guards_ns: 0,
                    exception: None,
                    value: copied,
                };
                let (wrong, _) = Prepared::new(args.clone())
                    .unwrap()
                    .complete(&alternative)
                    .unwrap();
                assert_eq!(hashes.arguments, wrong.arguments);
                assert_ne!(hashes.outcome, wrong.outcome);
            }
            if mode == "mutation" {
                assert_eq!(
                    args.item(0)
                        .unwrap()
                        .item(0)
                        .unwrap()
                        .scalar_bytes()
                        .unwrap(),
                    vec![2]
                );
            }
            let (hashes, retained) = prepared.complete(&result).unwrap();
            assert!(retained.anchors_in_identity_order());
            let kind = result.value.kind().unwrap();
            native.release_invocation().unwrap();
            assert!(unsafe { (native.api.result)(native.state.as_ptr()) }.is_null());
            assert_eq!(
                result.value.kind().unwrap(),
                kind,
                "snapshot owns its references"
            );
            if let Some(value) = previous {
                assert_eq!(value, hashes);
            }
            previous = Some(hashes);
            phase.retain(retained);
            native.validate().unwrap();
        }
        phase.finish(&native).unwrap();
    }
}
