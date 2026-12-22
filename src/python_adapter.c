/* Native interpreter bridge. No framing, nonce, driver frame or validation
 * object is installed in the submitted function's Python namespace. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <mach/mach.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define SP_EXPORT __attribute__((visibility("default")))
typedef struct {
    PyObject *sys, *builtins, *modules, *original_import;
    PyObject *public_builtins, *sys_facade, *sys_calls, *allowed, *loaded;
    PyObject *graph_names, *stdlib_names, *trusted_scopes;
    PyObject *gc_enabled, *gc_threshold, *gc_frozen, *perf, *tzset, *time_module;
    PyObject *get_switch, *get_trace, *get_profile;
    PyObject *monitoring, *monitoring_get_tool, *monitoring_get_events;
    unsigned long monitoring_events_base[6];
    PyObject *scope, *function, *result, *exception_type, *exception_value, *exception_args;
    PyObject *builtins_base, *public_base, *modules_base, *scope_base, *facade_base;
    PyObject *defaults, *kwdefaults, *kwdefaults_base, *attributes, *attributes_base;
    PyObject *annotations, *annotations_base, *code;
    PyObject *trace_base, *profile_base, *exception_types, *exception_names, *exception_metadata;
    Py_tracefunc trace_function_base, profile_function_base;
    PyObject *trace_object_base, *profile_object_base;
    long threshold_base[3];
    Py_ssize_t frozen_base;
    int enabled_base, recursion_base, sealed, closed, violation, timezone_import, bootstrap;
    double switch_base;
    mach_msg_type_number_t threads_base;
    uint64_t elapsed_ns;
    char error[256];
    char settings[512];
} Sp;
static Sp *current;
static char initial_error[256];
static int fail(Sp *s, const char *message) {
    if (s && !s->error[0]) snprintf(s->error, sizeof(s->error), "%s", message);
    return 0;
}
SP_EXPORT const char *sp_error(Sp *s) { return s ? s->error : initial_error; }
SP_EXPORT void sp_inc(PyObject *value) { Py_XINCREF(value); }
SP_EXPORT void sp_dec(PyObject *value) { Py_XDECREF(value); }
static PyObject *deny(const char *name) {
    if (current) {
        current->violation = 1;
        fail(current, name);
    }
    PyErr_SetString(PyExc_RuntimeError, name);
    return NULL;
}
#define DENY_HOOK(name) \
static PyObject *deny_##name(PyObject *self, PyObject *args) { \
    (void)self; (void)args; return deny("not supported: sys." #name); \
}
DENY_HOOK(settrace)
DENY_HOOK(setprofile)
DENY_HOOK(addaudithook)
#define SYS_CALL(name) \
static PyObject *public_##name(PyObject *self, PyObject *args) { \
    (void)self; \
    PyObject *fn = current ? PyDict_GetItemString(current->sys_calls, #name) : NULL; \
    if (!fn) return deny("interpreter adapter unavailable"); \
    return PyObject_CallObject(fn, args); \
}
SYS_CALL(getrecursionlimit)
SYS_CALL(setrecursionlimit)
SYS_CALL(getswitchinterval)
SYS_CALL(setswitchinterval)
SYS_CALL(gettrace)
SYS_CALL(getprofile)
static PyMethodDef sys_methods[] = {
#define SYS_METHOD(name) {#name, public_##name, METH_VARARGS, NULL}
    SYS_METHOD(getrecursionlimit), SYS_METHOD(setrecursionlimit),
    SYS_METHOD(getswitchinterval), SYS_METHOD(setswitchinterval),
    SYS_METHOD(gettrace), SYS_METHOD(getprofile),
#undef SYS_METHOD
    {"settrace", deny_settrace, METH_VARARGS, NULL},
    {"setprofile", deny_setprofile, METH_VARARGS, NULL},
    {"addaudithook", deny_addaudithook, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL}
};
static int banned_module(const char *name) {
    static const char *names[] = {"gc", "weakref", "_weakref", "atexit", "signal", "_signal",
        "os", "posix", "_thread", "threading", "multiprocessing", "subprocess", "ctypes",
        "_ctypes", "mmap", "fcntl", "resource", "socket", "_socket", "_posixsubprocess",
        "_multiprocessing", "importlib", "_imp", "marshal", "pickle", "builtins", NULL};
    size_t length = strcspn(name, ".");
    for (size_t i = 0; names[i]; ++i)
        if (strlen(names[i]) == length && !strncmp(name, names[i], length)) return 1;
    return 0;
}
static int control_module(const char *name) {
    static const char *names[]={"gc","atexit","signal","_signal","ctypes","_ctypes","mmap","fcntl","resource","socket","_socket","_posixsubprocess","_multiprocessing","multiprocessing","subprocess",NULL};
    size_t length=strcspn(name,".");
    for (size_t i=0;names[i];++i) if (strlen(names[i])==length && !strncmp(name,names[i],length)) return 1;
    return 0;
}
static int scope_member(Sp *s,PyObject *globals,int startup) {
    if (!PyDict_CheckExact(globals)) return 0;
    if (startup) {
        PyObject *name=PyDict_GetItemString(globals,"__name__");
        if (!name || !PyUnicode_CheckExact(name)) return 0;
        const char *text=PyUnicode_AsUTF8(name);if (!text) return 0;
        int bootstrap=!strcmp(text,"_frozen_importlib") || !strcmp(text,"_frozen_importlib_external") || !strcmp(text,"importlib._bootstrap") || !strcmp(text,"importlib._bootstrap_external") || !strcmp(text,"encodings") || !strcmp(text,"codecs");
        if (!bootstrap && (!s->stdlib_names || PySet_Contains(s->stdlib_names,name)!=1)) return 0;
        PyObject *module=PyDict_GetItemWithError(s->modules,name);
        return module && PyModule_CheckExact(module) && PyModule_GetDict(module)==globals;
    }
    if (!s->trusted_scopes) return 0;
    PyObject *key=PyLong_FromVoidPtr(globals); if (!key) return 0;
    int found=PySet_Contains(s->trusted_scopes,key)==1;Py_DECREF(key);return found;
}
static PyObject *guard_import(PyObject *self, PyObject *args) {
    (void)self;
    PyObject *name, *globals = Py_None, *locals = Py_None, *fromlist = Py_None;
    int level = 0;
    if (!PyArg_ParseTuple(args, "O|OOOi:__import__", &name, &globals, &locals, &fromlist, &level))
        return NULL;
    (void)locals;
    if (!current || !PyUnicode_CheckExact(name)) return deny("not supported: dynamic import");
    const char *text = PyUnicode_AsUTF8(name);
    if (!text) return NULL;
    char resolved[1024];
    if (level) {
        if (!PyDict_CheckExact(globals)) return deny("not supported: relative import context");
        PyObject *package = PyDict_GetItemString(globals, "__package__");
        if (!package || !PyUnicode_CheckExact(package)) return deny("not supported: relative import context");
        const char *base = PyUnicode_AsUTF8(package);
        if (!base || strlen(base) + strlen(text) + 2 >= sizeof(resolved))
            return deny("not supported: import name limit");
        snprintf(resolved, sizeof(resolved), "%s", base);
        for (int i = 1; i < level; ++i) {
            char *dot = strrchr(resolved, '.');
            if (!dot) return deny("not supported: relative import outside package");
            *dot = 0;
        }
        if (*text) { strcat(resolved, "."); strcat(resolved, text); }
        text = resolved;
    }
    /* tzset is a pinned C builtin that internally requests the existing time
     * module. This private scope neither imports code nor admits time to the
     * submitted function's import surface. */
    if (current->timezone_import && !strcmp(text, "time"))
        return Py_NewRef(current->time_module);
    int trusted=scope_member(current,globals,current->bootstrap);
    if (current->bootstrap) {
        if (control_module(text) || (banned_module(text) && globals!=Py_None && !trusted)) {
            char message[1200];snprintf(message,sizeof(message),"not supported: prohibited dependency %s during initialization",text);return deny(message);
        }
        if (!strcmp(text,"sys") && globals!=Py_None && !trusted) return Py_NewRef(current->sys_facade);
        PyObject *key=PyUnicode_FromString(text);if (!key) return NULL;
        int allowed=trusted || globals==Py_None || (current->graph_names && PySet_Contains(current->graph_names,key)==1);
        Py_DECREF(key);
        if (!allowed) {char message[1200];snprintf(message,sizeof(message),"not supported: dependency %s not admitted during initialization",text);return deny(message);}
        return PyObject_CallObject(current->original_import,args);
    }
    if (control_module(text) || (!trusted && banned_module(text))) return deny("not supported: prohibited dependency");
    if (!trusted && !strcmp(text, "sys")) return Py_NewRef(current->sys_facade);
    PyObject *key = PyUnicode_FromString(text);
    if (!key) return NULL;
    int allowed = PySet_Contains(current->allowed, key);
    if (!trusted && allowed != 1) { Py_DECREF(key); return deny("not supported: dependency not admitted"); }
    if (!current->closed) {
        Py_DECREF(key);
        return PyObject_CallObject(current->original_import, args);
    }
    PyObject *table=trusted ? current->modules : current->loaded;
    PyObject *module = PyDict_GetItemWithError(table, key);
    Py_DECREF(key);
    if (!module) return deny("not supported: dependency not preloaded");
    if (fromlist == Py_None || (PyTuple_CheckExact(fromlist) && PyTuple_GET_SIZE(fromlist) == 0)) {
        size_t length = strcspn(text, ".");
        if (length != strlen(text)) {
            key = PyUnicode_FromStringAndSize(text, (Py_ssize_t)length);
            if (!key) return NULL;
            module = PyDict_GetItemWithError(table, key);
            Py_DECREF(key);
            if (!module) return deny("not supported: package root not preloaded");
        }
    }
    if (fromlist!=Py_None && PyTuple_CheckExact(fromlist)) {
        PyObject *namespace=PyModule_CheckExact(module) ? PyModule_GetDict(module) : NULL;
        for (Py_ssize_t i=0;i<PyTuple_GET_SIZE(fromlist);++i) {
            PyObject *name=PyTuple_GET_ITEM(fromlist,i);
            if (!namespace || !PyUnicode_CheckExact(name) || !PyDict_GetItemWithError(namespace,name))
                return deny("not supported: incomplete admitted import binding");
        }
    }
    return Py_NewRef(module);
}
static PyMethodDef import_method = {"__import__", guard_import, METH_VARARGS, NULL};
static PyObject *attribute(PyObject *value, const char *name) {
    return value ? PyObject_GetAttrString(value, name) : NULL;
}
static int store(PyObject *dict, const char *key, PyObject *value) {
    if (!value) return 0;
    int result = PyDict_SetItemString(dict, key, value) == 0;
    Py_DECREF(value);
    return result;
}
static int string_keys(PyObject *dict) {
    if (!PyDict_CheckExact(dict)) return 0;
    Py_ssize_t position = 0;
    PyObject *key, *value;
    while (PyDict_Next(dict, &position, &key, &value))
        if (!PyUnicode_CheckExact(key)) return 0;
    return 1;
}
static int same_map(PyObject *dict, PyObject *base) {
    if (!dict || !base || !string_keys(dict) || PyDict_Size(dict) != PyDict_Size(base)) return 0;
    Py_ssize_t position = 0;
    PyObject *key, *value;
    while (PyDict_Next(dict, &position, &key, &value))
        if (PyDict_GetItemWithError(base, key) != value) return 0;
    return !PyErr_Occurred();
}
static int threads(mach_msg_type_number_t *count) {
    thread_act_array_t list;
    kern_return_t result = task_threads(mach_task_self(), &list, count);
    if (result != KERN_SUCCESS) return 0;
    for (mach_msg_type_number_t i = 0; i < *count; ++i) mach_port_deallocate(mach_task_self(), list[i]);
    return vm_deallocate(mach_task_self(), (vm_address_t)list,
                         (vm_size_t)(*count * sizeof(thread_t))) == KERN_SUCCESS;
}
static int scalar_state(Sp *s, int *enabled, long threshold[3], Py_ssize_t *frozen, double *interval) {
    PyObject *a = PyObject_CallNoArgs(s->gc_enabled);
    PyObject *b = PyObject_CallNoArgs(s->gc_threshold);
    PyObject *c = PyObject_CallNoArgs(s->gc_frozen);
    PyObject *d = PyObject_CallNoArgs(s->get_switch);
    int ok = a && b && c && d && PyBool_Check(a) && PyTuple_CheckExact(b)
        && PyTuple_GET_SIZE(b) == 3 && PyLong_CheckExact(c) && PyFloat_CheckExact(d);
    if (ok) {
        *enabled = a == Py_True;
        for (int i = 0; i < 3; ++i) {
            PyObject *value = PyTuple_GET_ITEM(b, i);
            if (!PyLong_CheckExact(value)) { ok = 0; break; }
            threshold[i] = PyLong_AsLong(value);
        }
        *frozen = PyLong_AsSsize_t(c);
        *interval = PyFloat_AS_DOUBLE(d);
        if (PyErr_Occurred()) ok = 0;
    }
    Py_XDECREF(a); Py_XDECREF(b); Py_XDECREF(c); Py_XDECREF(d);
    return ok;
}
/* Read exact type storage, never a candidate-controlled class attribute hook. */
static int pin_exception(Sp *s,PyObject *value,const char *module,int require_owner) {
    if (!PyType_Check(value) || !PyType_IsSubtype((PyTypeObject *)value,(PyTypeObject *)PyExc_BaseException)) return 1;
    if (require_owner) {
        PyObject *namespace=PyType_GetDict((PyTypeObject *)value);
        if (!namespace || !PyDict_CheckExact(namespace)) return 0;
        PyObject *owner=PyDict_GetItemString(namespace,"__module__");
        PyObject *expected=PyUnicode_FromString(module);if (!expected) return 0;
        int same=owner && PyUnicode_CheckExact(owner) && PyUnicode_Compare(owner,expected)==0;
        Py_DECREF(expected);if (!same) return !PyErr_Occurred();
    }
    PyObject *key=PyLong_FromVoidPtr(value);if (!key) return 0;
    if (PyDict_Contains(s->exception_names,key)==1) {Py_DECREF(key);return 1;}
    PyObject *qualname=PyType_GetQualName((PyTypeObject *)value);
    PyObject *name=qualname && PyUnicode_CheckExact(qualname) && PyUnicode_GetLength(qualname)<=1024 ? PyUnicode_FromFormat("%s.%U",module,qualname) : NULL;
    Py_XDECREF(qualname);
    Py_ssize_t length=0;const char *text=name ? PyUnicode_AsUTF8AndSize(name,&length) : NULL;
    int okay=text && !memchr(text,0,(size_t)length) && PyList_Append(s->exception_types,value)==0 && PyDict_SetItem(s->exception_names,key,name)==0;
    if (okay && PyType_HasFeature((PyTypeObject *)value,Py_TPFLAGS_HEAPTYPE)) {
        PyTypeObject *type=(PyTypeObject *)value;PyObject *namespace=PyType_GetDict(type);
        PyObject *owner=namespace ? PyDict_GetItemString(namespace,"__module__") : NULL;
        PyObject *qual=((PyHeapTypeObject *)type)->ht_qualname;
        PyObject *record=PyTuple_Pack(5,value,owner ? owner : Py_None,qual ? qual : Py_None,type->tp_mro ? type->tp_mro : Py_None,type->tp_bases ? type->tp_bases : Py_None);
        okay=record && PyList_Append(s->exception_metadata,record)==0;Py_XDECREF(record);
    }
    Py_XDECREF(name);Py_DECREF(key);return okay;
}
SP_EXPORT Sp *sp_create(const char *program, const char *home, const char *stdlib,
                       const char *prefix, const char *base_program,
                       const char *const *paths, size_t path_count, uint64_t seed) {
    if (current || Py_IsInitialized()) {
        snprintf(initial_error, sizeof(initial_error), "one interpreter per owned worker is required");
        return NULL;
    }
    PyConfig config;
    PyConfig_InitIsolatedConfig(&config);
    config.site_import = 0; config.user_site_directory = 0; config.write_bytecode = 0;
    config.parse_argv = 0; config.install_signal_handlers = 0;
    config.use_hash_seed = 1; config.hash_seed = (unsigned long)seed;
    PyStatus status = PyConfig_SetBytesString(&config, &config.program_name, program);
    if (!PyStatus_Exception(status)) status = PyConfig_SetBytesString(&config, &config.executable, program);
    if (!PyStatus_Exception(status)) status = PyConfig_SetBytesString(&config, &config.prefix, prefix);
    if (!PyStatus_Exception(status)) status = PyConfig_SetBytesString(&config, &config.exec_prefix, prefix);
    if (!PyStatus_Exception(status)) status = PyConfig_SetBytesString(&config, &config.base_prefix, home);
    if (!PyStatus_Exception(status)) status = PyConfig_SetBytesString(&config, &config.base_exec_prefix, home);
    if (!PyStatus_Exception(status)) status = PyConfig_SetBytesString(&config, &config.base_executable, base_program);
    wchar_t *path = Py_DecodeLocale(stdlib, NULL);
    char dynamic[4096];
    int fit = snprintf(dynamic, sizeof(dynamic), "%s/lib-dynload", stdlib);
    wchar_t *extensions = fit > 0 && (size_t)fit < sizeof(dynamic) ? Py_DecodeLocale(dynamic, NULL) : NULL;
    if (path && extensions && !PyStatus_Exception(status)) {
        config.module_search_paths_set = 1;
        if (path_count > 32) status = PyStatus_Error("Python search path exceeds 32 roots");
        for (size_t i=0; i<path_count && !PyStatus_Exception(status); ++i) {
            wchar_t *extra=Py_DecodeLocale(paths[i], NULL);
            if (!extra) { status=PyStatus_Error("invalid Python snapshot search path"); break; }
            status=PyWideStringList_Append(&config.module_search_paths,extra);
            PyMem_RawFree(extra);
        }
        if (!PyStatus_Exception(status)) status = PyWideStringList_Append(&config.module_search_paths, path);
        if (!PyStatus_Exception(status)) status = PyWideStringList_Append(&config.module_search_paths, extensions);
    } else {
        status = PyStatus_Error("invalid runtime search path");
    }
    PyMem_RawFree(path); PyMem_RawFree(extensions);
    if (!PyStatus_Exception(status)) status = Py_InitializeFromConfig(&config);
    if (PyStatus_Exception(status)) snprintf(initial_error, sizeof(initial_error), "%s", status.err_msg ? status.err_msg : "interpreter initialization failed");
    PyConfig_Clear(&config);
    if (PyStatus_Exception(status)) return NULL;
    Sp *s = calloc(1, sizeof(*s));
    if (!s) { snprintf(initial_error, sizeof(initial_error), "adapter allocation failed"); return NULL; }
    current = s;
    s->sys = PyImport_ImportModule("sys");
    s->builtins = PyImport_ImportModule("builtins");
    PyObject *gc = PyImport_ImportModule("gc"), *time = PyImport_ImportModule("time");
    s->gc_enabled = attribute(gc, "isenabled"); s->gc_threshold = attribute(gc, "get_threshold");
    s->gc_frozen = attribute(gc, "get_freeze_count"); s->perf = attribute(time, "perf_counter_ns");
    s->tzset = attribute(time, "tzset");
    s->time_module = Py_XNewRef(time);
    s->get_switch = attribute(s->sys, "getswitchinterval");
    s->get_trace = attribute(s->sys, "gettrace"); s->get_profile = attribute(s->sys, "getprofile");
    s->monitoring = attribute(s->sys, "monitoring");
    s->monitoring_get_tool = s->monitoring ? attribute(s->monitoring, "get_tool") : NULL;
    s->monitoring_get_events = s->monitoring ? attribute(s->monitoring, "get_events") : NULL;
    s->modules = Py_NewRef(PyImport_GetModuleDict());
    s->public_builtins = PyDict_New(); s->sys_facade = PyModule_New("sys");
    s->sys_calls = PyDict_New(); s->allowed = PySet_New(NULL); s->loaded = PyDict_New();
    s->exception_types = PyList_New(0);
    s->exception_names = PyDict_New();
    s->exception_metadata = PyList_New(0);
    if (!s->sys || !s->builtins || !s->gc_enabled || !s->gc_threshold || !s->gc_frozen || !s->perf
        || !s->monitoring || !s->monitoring_get_tool || !s->monitoring_get_events
        || !PyModule_CheckExact(s->monitoring) || !PyCFunction_Check(s->monitoring_get_tool) || !PyCFunction_Check(s->monitoring_get_events)
        || !s->get_switch || !s->get_trace || !s->get_profile || !s->tzset || !s->time_module || !s->public_builtins || !s->sys_facade
        || !s->sys_calls || !s->allowed || !s->loaded || !s->exception_types || !s->exception_names || !s->exception_metadata)
        { fail(s, "cannot initialize private runtime controls"); return s; }
    PyObject *builtins = PyModule_GetDict(s->builtins);
    s->original_import = Py_NewRef(PyDict_GetItemString(builtins, "__import__"));
    const char *safe[] = {"abs", "all", "any", "ascii", "bin", "bool", "chr", "dict", "divmod", "enumerate",
        "filter", "float", "format", "frozenset", "hash", "hex", "int", "isinstance", "issubclass", "iter",
        "len", "list", "map", "max", "min", "next", "oct", "ord", "pow", "range", "repr", "reversed",
        "round", "set", "slice", "sorted", "str", "sum", "tuple", "zip", "__build_class__", NULL};
    for (int i = 0; safe[i]; ++i) {
        PyObject *value = PyDict_GetItemString(builtins, safe[i]);
        if (!value || PyDict_SetItemString(s->public_builtins, safe[i], value))
            { fail(s, "cannot prepare builtin surface"); return s; }
    }
    Py_ssize_t position = 0;
    PyObject *key, *value;
    while (PyDict_Next(builtins, &position, &key, &value)) {
        if (PyType_Check(value) && PyType_IsSubtype((PyTypeObject *)value, (PyTypeObject *)PyExc_BaseException)) {
            if (!pin_exception(s,value,"builtins",0) || PyDict_SetItem(s->public_builtins, key, value))
                { fail(s, "cannot pin builtin exception identities"); return s; }
        }
    }
    for (PyMethodDef *method = sys_methods; method->ml_name; ++method) {
        if (!strncmp(method->ml_name, "settrace", 8) || !strcmp(method->ml_name, "setprofile") || !strcmp(method->ml_name, "addaudithook")) {
            if (!store(PyModule_GetDict(s->sys), method->ml_name, PyCFunction_NewEx(method, NULL, NULL)))
                { fail(s, "cannot restrict interpreter callback registration"); return s; }
        } else if (!store(s->sys_calls, method->ml_name, attribute(s->sys, method->ml_name)))
            { fail(s, "cannot capture private interpreter controls"); return s; }
        if (!store(PyModule_GetDict(s->sys_facade), method->ml_name, PyCFunction_NewEx(method, NULL, NULL)))
            { fail(s, "cannot construct interpreter facade"); return s; }
    }
    const char *constants[] = {"version_info", "maxsize", "float_info", "int_info", NULL};
    for (int i = 0; constants[i]; ++i)
        if (!store(PyModule_GetDict(s->sys_facade), constants[i], attribute(s->sys, constants[i])))
            { fail(s, "cannot capture interpreter constants"); return s; }
    PyObject *guard = PyCFunction_NewEx(&import_method, NULL, NULL);
    if (!guard || PyDict_SetItemString(builtins, "__import__", guard)
        || PyDict_SetItemString(s->public_builtins, "__import__", guard))
        { Py_XDECREF(guard); fail(s, "cannot install admitted import surface"); return s; }
    Py_DECREF(guard);
    if (PyDict_DelItemString(s->modules, "gc")) { fail(s, "cannot privatize GC controls"); return s; }
    Py_XDECREF(gc); Py_XDECREF(time);
    return s;
}
SP_EXPORT int sp_allow(Sp *s, const char *name) {
    if (s->closed || banned_module(name)) return fail(s, "not supported: dependency admission");
    PyObject *key = PyUnicode_FromString(name);
    if (!key) return fail(s, "dependency name allocation failed");
    int ok = PySet_Add(s->allowed, key) == 0;
    Py_DECREF(key);
    return ok;
}
static PyObject *name_set(const char *names) {
    PyObject *result=PySet_New(NULL);if (!result) return NULL;
    const char *start=names;
    while (*start) {
        const char *end=strchr(start,'\n');size_t length=end ? (size_t)(end-start) : strlen(start);
        if (!length || length>1024) {Py_DECREF(result);return NULL;}
        PyObject *key=PyUnicode_FromStringAndSize(start,(Py_ssize_t)length);
        if (!key || PySet_Add(result,key)) {Py_XDECREF(key);Py_DECREF(result);return NULL;}
        Py_DECREF(key);if (!end) break;start=end+1;
    }
    return result;
}
SP_EXPORT int sp_graph(Sp *s,const char *modules,const char *stdlib) {
    if (s->sealed || s->closed || s->error[0]) return fail(s,"invalid dependency graph phase");
    s->graph_names=name_set(modules);s->stdlib_names=name_set(stdlib);
    if (!s->graph_names || !s->stdlib_names) return fail(s,"invalid dependency graph names");
    s->bootstrap=1;
    const char *start=modules;
    while (*start) {
        const char *end=strchr(start,'\n');size_t length=end ? (size_t)(end-start) : strlen(start);
        char name[1025];memcpy(name,start,length);name[length]=0;
        /* This private startup API imports the already-admitted root directly;
         * source-level imports still pass through guard_import. */
        PyObject *module=PyObject_CallFunction(s->original_import,"s",name);
        if (!module) {s->bootstrap=0;PyErr_Clear();return fail(s,"not supported: dependency initialization failed");}
        Py_DECREF(module);if (!end) break;start=end+1;
    }
    s->bootstrap=0;
    return !s->violation;
}
static int public_value(Sp *s,PyObject *value) {
    if (PyType_Check(value) && (Py_TYPE(value)!=&PyType_Type || PyType_IsSubtype((PyTypeObject *)value,&PyType_Type))) return 0;
    static const char *names[]={"type","object","__build_class__","__import__","eval","exec","compile","globals","locals","vars","getattr","setattr","delattr","dir","breakpoint","input","open","print",NULL};
    PyObject *builtins=PyModule_GetDict(s->builtins);
    for (size_t i=0;names[i];++i) if (value==PyDict_GetItemString(builtins,names[i])) return 0;
    return 1;
}
static int seal_modules(Sp *s) {
    s->trusted_scopes=PySet_New(NULL);if (!s->trusted_scopes) return 0;
    Py_ssize_t position=0;PyObject *key,*module;Py_hash_t hash;
    while (PyDict_Next(s->modules,&position,&key,&module)) if (PyModule_CheckExact(module)) {
        PyObject *pointer=PyLong_FromVoidPtr(PyModule_GetDict(module));
        if (!pointer || PySet_Add(s->trusted_scopes,pointer)) {Py_XDECREF(pointer);return 0;}Py_DECREF(pointer);
        if (s->graph_names && PySet_Contains(s->graph_names,key)==1) {
            const char *owner=PyUnicode_CheckExact(key) ? PyUnicode_AsUTF8(key) : NULL;
            if (!owner) return 0;
            Py_ssize_t item=0;PyObject *name,*value;
            while (PyDict_Next(PyModule_GetDict(module),&item,&name,&value)) if (!pin_exception(s,value,owner,1)) return 0;
        }
    }
    position=0;
    while (_PySet_NextEntry(s->allowed,&position,&key,&hash)) {
        module=PyDict_GetItemWithError(s->modules,key);const char *name=PyUnicode_AsUTF8(key);
        PyObject *facade=name && !strcmp(name,"sys") ? Py_NewRef(s->sys_facade) : (name ? PyModule_New(name) : NULL);
        if (!module || !PyModule_CheckExact(module) || !facade || PyDict_SetItem(s->loaded,key,facade)) {Py_XDECREF(facade);return 0;}Py_DECREF(facade);
    }
    position=0;
    while (PyDict_Next(s->loaded,&position,&key,&module)) {
        if (module==s->sys_facade) continue;
        PyObject *original=PyDict_GetItemWithError(s->modules,key);PyObject *source=PyModule_GetDict(original),*target=PyModule_GetDict(module);
        Py_ssize_t field=0;PyObject *name,*value;
        while (PyDict_Next(source,&field,&name,&value)) {
            if (!PyUnicode_CheckExact(name)) return 0;
            const char *text=PyUnicode_AsUTF8(name);if (!text) return 0;if (text[0]=='_' || !public_value(s,value)) continue;
            if (PyModule_CheckExact(value)) {
                PyObject *module_name=PyDict_GetItemString(PyModule_GetDict(value),"__name__");
                value=module_name ? PyDict_GetItemWithError(s->loaded,module_name) : NULL;if (!value) continue;
            }
            if (PyDict_SetItem(target,name,value)) return 0;
        }
    }
    return !PyErr_Occurred();
}
SP_EXPORT int sp_compile(Sp *s, const char *source, const char *entry) {
    if (s->sealed || s->error[0]) return fail(s, "adapter already sealed or failed");
    s->scope = PyDict_New();
    if (!s->scope || PyDict_SetItemString(s->scope, "__builtins__", s->public_builtins)
        || !store(s->scope, "__name__", PyUnicode_FromString("measured")))
        return fail(s, "cannot allocate measured namespace");
    PyObject *result = PyRun_StringFlags(source, Py_file_input, s->scope, s->scope, NULL);
    if (!result) { PyErr_Clear(); return fail(s, "not supported: declaration initialization failed"); }
    Py_DECREF(result);
    s->function = PyDict_GetItemString(s->scope, entry);
    if (!s->function || !PyFunction_Check(s->function)) return fail(s, "entry must be an exact Python function");
    Py_INCREF(s->function);
    return 1;
}
/* Retained C getters inspect the interpreter's monitoring registry, not a public facade. */
static int monitoring_state(Sp *s, int capture) {
    if (PyDict_GetItemString(PyModule_GetDict(s->sys), "monitoring") != s->monitoring
        || PyDict_GetItemString(PyModule_GetDict(s->monitoring), "get_tool") != s->monitoring_get_tool
        || PyDict_GetItemString(PyModule_GetDict(s->monitoring), "get_events") != s->monitoring_get_events)
        return fail(s, "not supported: sys.monitoring identity changed");
    for (int id=0; id<6; ++id) {
        PyObject *tool=PyObject_CallFunction(s->monitoring_get_tool, "i", id);
        PyObject *events=PyObject_CallFunction(s->monitoring_get_events, "i", id);
        unsigned long mask=events && PyLong_CheckExact(events) ? PyLong_AsUnsignedLong(events) : (unsigned long)-1;
        int unchanged=tool==Py_None && mask==0 && !PyErr_Occurred();
        Py_XDECREF(tool); Py_XDECREF(events);
        if (!unchanged || (!capture && mask!=s->monitoring_events_base[id]))
            return fail(s, "not supported: sys.monitoring interpreter state changed");
        if (capture) s->monitoring_events_base[id]=mask;
    }
    return 1;
}
SP_EXPORT int sp_seal(Sp *s) {
    if (s->error[0] || s->violation || !s->function || s->sealed) return fail(s, "cannot seal interpreter baseline");
    if (!scalar_state(s, &s->enabled_base, s->threshold_base, &s->frozen_base, &s->switch_base)
        || !threads(&s->threads_base)) return fail(s, "cannot capture interpreter state");
    if (!s->enabled_base) return fail(s, "normal GC must be enabled before the interpreter baseline");
    if (!monitoring_state(s, 1)) return 0;
    s->recursion_base = Py_GetRecursionLimit();
    s->trace_base = PyObject_CallNoArgs(s->get_trace); s->profile_base = PyObject_CallNoArgs(s->get_profile);
    PyThreadState *thread = PyThreadState_Get();
    s->trace_function_base = thread->c_tracefunc; s->profile_function_base = thread->c_profilefunc;
    s->trace_object_base = Py_XNewRef(thread->c_traceobj); s->profile_object_base = Py_XNewRef(thread->c_profileobj);
    s->builtins_base = PyDict_Copy(PyModule_GetDict(s->builtins));
    s->public_base = PyDict_Copy(s->public_builtins); s->modules_base = PyDict_Copy(s->modules);
    s->scope_base = PyDict_Copy(s->scope);
    s->facade_base = PyDict_Copy(PyModule_GetDict(s->sys_facade));
    s->defaults = Py_XNewRef(PyFunction_GetDefaults(s->function));
    s->kwdefaults = Py_XNewRef(PyFunction_GetKwDefaults(s->function));
    s->kwdefaults_base = s->kwdefaults ? PyDict_Copy(s->kwdefaults) : NULL;
    s->attributes = attribute(s->function, "__dict__");
    s->attributes_base = s->attributes ? PyDict_Copy(s->attributes) : NULL;
    s->annotations = PyFunction_GetAnnotations(s->function);
    Py_XINCREF(s->annotations);
    s->annotations_base = s->annotations ? PyDict_Copy(s->annotations) : NULL;
    s->code = Py_NewRef(PyFunction_GetCode(s->function));
    if (!s->builtins_base || !s->public_base || !s->modules_base || !s->scope_base || !s->facade_base
        || !s->attributes_base || !s->trace_base || !s->profile_base || !s->code || PyErr_Occurred())
        return fail(s, "cannot capture immutable interpreter baseline");
    if (!seal_modules(s)) return fail(s,"not supported: incomplete preloaded module graph");
    s->closed = 1;
    s->sealed = 1;
    return 1;
}
SP_EXPORT int sp_validate(Sp *s) {
    if (!s->sealed || s->error[0] || s->violation) return fail(s, "interpreter policy violation");
    if (!monitoring_state(s, 0)) return 0;
    for (Py_ssize_t i=0;i<PyList_GET_SIZE(s->exception_metadata);++i) {
        PyObject *record=PyList_GET_ITEM(s->exception_metadata,i);PyTypeObject *type=(PyTypeObject *)PyTuple_GET_ITEM(record,0);
        PyObject *namespace=PyType_GetDict(type);PyObject *owner=namespace ? PyDict_GetItemString(namespace,"__module__") : NULL;
        PyObject *qual=((PyHeapTypeObject *)type)->ht_qualname;
        if ((owner ? owner : Py_None)!=PyTuple_GET_ITEM(record,1) || (qual ? qual : Py_None)!=PyTuple_GET_ITEM(record,2)
            || (type->tp_mro ? type->tp_mro : Py_None)!=PyTuple_GET_ITEM(record,3) || (type->tp_bases ? type->tp_bases : Py_None)!=PyTuple_GET_ITEM(record,4))
            return fail(s,"Python exception class identity changed");
    }
    int enabled; long threshold[3]; Py_ssize_t frozen; double interval;
    mach_msg_type_number_t count;
    if (!scalar_state(s, &enabled, threshold, &frozen, &interval) || !threads(&count))
        return fail(s, "cannot validate interpreter state");
    PyObject *trace = PyObject_CallNoArgs(s->get_trace), *profile = PyObject_CallNoArgs(s->get_profile);
    int hooks = trace && profile && trace == s->trace_base && profile == s->profile_base;
    Py_XDECREF(trace); Py_XDECREF(profile);
    PyThreadState *thread = PyThreadState_Get();
    if (!hooks || thread->c_tracefunc != s->trace_function_base || thread->c_profilefunc != s->profile_function_base
        || thread->c_traceobj != s->trace_object_base || thread->c_profileobj != s->profile_object_base
        || enabled != s->enabled_base || frozen != s->frozen_base || interval != s->switch_base
        || memcmp(threshold, s->threshold_base, sizeof(threshold)) || count != s->threads_base
        || Py_GetRecursionLimit() != s->recursion_base)
        return fail(s, "not supported: interpreter state changed");
    if (PyImport_GetModuleDict() != s->modules || PyDict_GetItemString(PyModule_GetDict(s->sys), "modules") != s->modules
        || !same_map(s->modules, s->modules_base) || !same_map(PyModule_GetDict(s->builtins), s->builtins_base)
        || !same_map(s->public_builtins, s->public_base) || !same_map(s->scope, s->scope_base)
        || !same_map(PyModule_GetDict(s->sys_facade), s->facade_base))
        return fail(s, "not supported: builtins or module state changed");
    if (PyFunction_GetDefaults(s->function) != s->defaults || PyFunction_GetKwDefaults(s->function) != s->kwdefaults
        || (s->kwdefaults && !same_map(s->kwdefaults, s->kwdefaults_base))
        || PyFunction_GetAnnotations(s->function) != s->annotations
        || (s->annotations && !same_map(s->annotations, s->annotations_base))
        || PyFunction_GetCode(s->function) != s->code)
        return fail(s, "not supported: function default or annotation state changed");
    PyObject *attrs = attribute(s->function, "__dict__");
    int unchanged = attrs == s->attributes && same_map(attrs, s->attributes_base);
    Py_XDECREF(attrs);
    if (!unchanged) return fail(s, "not supported: function attribute state changed");
    return 1;
}
SP_EXPORT const char *sp_settings(Sp *s) {
    if (!sp_validate(s)) return NULL;
    int length=snprintf(s->settings,sizeof(s->settings),
        "{\"gc_enabled\":true,\"gc_thresholds\":[%ld,%ld,%ld],\"gc_frozen_objects\":%lld,\"recursion_limit\":%d,\"thread_switch_interval_seconds\":%.17g,\"live_os_threads\":%u,\"monitoring_active_tool_ids\":[],\"monitoring_events\":[%lu,%lu,%lu,%lu,%lu,%lu]}",
        s->threshold_base[0],s->threshold_base[1],s->threshold_base[2],(long long)s->frozen_base,
        s->recursion_base,s->switch_base,(unsigned)s->threads_base,
        s->monitoring_events_base[0],s->monitoring_events_base[1],s->monitoring_events_base[2],
        s->monitoring_events_base[3],s->monitoring_events_base[4],s->monitoring_events_base[5]);
    if (length<0 || (size_t)length>=sizeof(s->settings)) {fail(s,"interpreter settings exceeded bounds");return NULL;}
    return s->settings;
}
SP_EXPORT int sp_timezone(Sp *s, const char *zone) {
    if (strcmp(zone, "UTC") && strcmp(zone, "America/New_York")) return fail(s, "unsupported correctness timezone");
    if (s->error[0] || s->violation) return fail(s, "interpreter policy violation");
    if (s->sealed && !sp_validate(s)) return 0;
    if (setenv("TZ", zone, 1)) return fail(s, "cannot fix correctness timezone");
    s->timezone_import = 1;
    PyObject *result = PyObject_CallNoArgs(s->tzset);
    s->timezone_import = 0;
    if (!result) return fail(s, "cannot initialize correctness timezone");
    Py_DECREF(result);
    return s->sealed ? sp_validate(s) : 1;
}
SP_EXPORT int sp_release_invocation(Sp *s) {
    Py_CLEAR(s->result); Py_CLEAR(s->exception_type); Py_CLEAR(s->exception_value); Py_CLEAR(s->exception_args);
    return PyErr_Occurred() ? fail(s, "invocation release failed") : 1;
}
SP_EXPORT int sp_before_invoke(Sp *s) {
    if (!sp_validate(s)) return 0;
    return sp_release_invocation(s);
}
SP_EXPORT int sp_invoke(Sp *s, PyObject *args) {
    PyObject *before = PyObject_CallNoArgs(s->perf);
    if (!before) return fail(s, "private invocation clock failed");
    uint64_t start = PyLong_AsUnsignedLongLong(before);
    Py_DECREF(before);
    if (PyErr_Occurred()) return fail(s, "invalid invocation clock");
    s->result = PyObject_CallObject(s->function, args);
    if (!s->result) {
        s->exception_value = PyErr_GetRaisedException();
        if (s->exception_value) s->exception_type = Py_NewRef((PyObject *)Py_TYPE(s->exception_value));
    }
    PyObject *after = PyObject_CallNoArgs(s->perf);
    if (!after) return fail(s, "private invocation clock failed");
    uint64_t stop = PyLong_AsUnsignedLongLong(after);
    Py_DECREF(after);
    if (PyErr_Occurred() || stop <= start) return fail(s, "invalid invocation clock interval");
    s->elapsed_ns = stop - start;
    return 1;
}
SP_EXPORT int sp_after_invoke(Sp *s) {
    if (!sp_validate(s)) return 0;
    if (!s->result) {
        int pinned = 0;
        for (Py_ssize_t i = 0; i < PyList_GET_SIZE(s->exception_types); ++i)
            if (PyList_GET_ITEM(s->exception_types, i) == s->exception_type) { pinned = 1; break; }
        if (!pinned) return fail(s, "not supported: exception class identity");
        if (PyType_IsSubtype((PyTypeObject *)s->exception_type,(PyTypeObject *)PyExc_RecursionError) || PyType_IsSubtype((PyTypeObject *)s->exception_type,(PyTypeObject *)PyExc_MemoryError))
            return fail(s, "Python invocation exceeded an interpreter resource limit");
        if (!s->exception_value || Py_TYPE(s->exception_value) != (PyTypeObject *)s->exception_type)
            return fail(s, "not supported: exception value");
        s->exception_args = PyException_GetArgs(s->exception_value);
        if (!s->exception_args || !PyTuple_CheckExact(s->exception_args))
            return fail(s, "not supported: exception arguments");
    }
    return 1;
}
SP_EXPORT uint64_t sp_elapsed_ns(Sp *s) { return s->elapsed_ns; }
SP_EXPORT int sp_raised(Sp *s) { return s->result == NULL; }
SP_EXPORT PyObject *sp_result(Sp *s) { return Py_XNewRef(s->result ? s->result : s->exception_args); }
SP_EXPORT const char *sp_exception_name(Sp *s) {
    if (!s->exception_type) return NULL;
    PyObject *key=PyLong_FromVoidPtr(s->exception_type);if (!key) return NULL;
    PyObject *name=PyDict_GetItemWithError(s->exception_names,key);Py_DECREF(key);
    return name && PyUnicode_CheckExact(name) ? PyUnicode_AsUTF8(name) : NULL;
}
SP_EXPORT int sp_collect(Sp *s) {
    if (!sp_validate(s)) return 0;
    if (PyGC_Collect() < 0 || PyErr_Occurred()) return fail(s, "private full GC failed");
    return sp_validate(s);
}
SP_EXPORT int sp_kind(PyObject *value) {
    if (value == Py_None) return 1;
    if (PyBool_Check(value)) return 2;
    if (PyLong_CheckExact(value)) return 3;
    if (PyFloat_CheckExact(value)) return 4;
    if (PyUnicode_CheckExact(value)) return 5;
    if (PyList_CheckExact(value)) return 6;
    if (PyTuple_CheckExact(value)) return 7;
    if (PyDict_CheckExact(value)) return 8;
    if (PySet_CheckExact(value)) return 9;
    if (PyFrozenSet_CheckExact(value)) return 10;
    return 0;
}
SP_EXPORT int sp_boolean(PyObject *value) { return value == Py_True; }
SP_EXPORT double sp_float(PyObject *value) { return PyFloat_AS_DOUBLE(value); }
/* Encode exact Unicode storage directly; registered codec callbacks are not
 * part of value validation. Lone surrogates retain their three-byte form. */
static size_t utf8_width(Py_UCS4 c) { return c < 0x80 ? 1 : c < 0x800 ? 2 : c < 0x10000 ? 3 : 4; }
SP_EXPORT PyObject *sp_string_bytes(PyObject *value) {
    if (!PyUnicode_CheckExact(value)) return NULL;
    int kind = PyUnicode_KIND(value);
    void *data = PyUnicode_DATA(value);
    Py_ssize_t length = PyUnicode_GET_LENGTH(value);
    size_t bytes = 0;
    for (Py_ssize_t i = 0; i < length; i++) {
        bytes += utf8_width(PyUnicode_READ(kind, data, i));
        if (bytes > 8 * 1024 * 1024) { PyErr_SetString(PyExc_ValueError, "Python string byte limit"); return NULL; }
    }
    PyObject *result = PyBytes_FromStringAndSize(NULL, (Py_ssize_t)bytes);
    if (!result) return NULL;
    unsigned char *out = (unsigned char *)PyBytes_AS_STRING(result);
    for (Py_ssize_t i = 0; i < length; i++) {
        Py_UCS4 c = PyUnicode_READ(kind, data, i);
        if (c < 0x80) *out++ = (unsigned char)c;
        else if (c < 0x800) { *out++ = 0xc0 | (c >> 6); *out++ = 0x80 | (c & 0x3f); }
        else if (c < 0x10000) { *out++ = 0xe0 | (c >> 12); *out++ = 0x80 | ((c >> 6) & 0x3f); *out++ = 0x80 | (c & 0x3f); }
        else { *out++ = 0xf0 | (c >> 18); *out++ = 0x80 | ((c >> 12) & 0x3f); *out++ = 0x80 | ((c >> 6) & 0x3f); *out++ = 0x80 | (c & 0x3f); }
    }
    return result;
}
SP_EXPORT PyObject *sp_integer_bytes(PyObject *value) {
    size_t bits = _PyLong_NumBits(value);
    if (bits == (size_t)-1 && PyErr_Occurred()) return NULL;
    if (bits > 8 * 1024 * 1024) { PyErr_SetString(PyExc_ValueError, "integer encoding limit"); return NULL; }
    size_t length = bits / 8 + 1;
    PyObject *bytes = PyBytes_FromStringAndSize(NULL, (Py_ssize_t)length);
    if (bytes && _PyLong_AsByteArray((PyLongObject *)value, (unsigned char *)PyBytes_AS_STRING(bytes), length, 1, 1))
        Py_CLEAR(bytes);
    return bytes;
}
SP_EXPORT const unsigned char *sp_bytes_data(PyObject *value, Py_ssize_t *length) {
    *length = PyBytes_GET_SIZE(value);
    return (const unsigned char *)PyBytes_AS_STRING(value);
}
SP_EXPORT Py_ssize_t sp_length(PyObject *value) {
    switch (sp_kind(value)) {
        case 6: return PyList_GET_SIZE(value);
        case 7: return PyTuple_GET_SIZE(value);
        case 8: return PyDict_Size(value);
        case 9: case 10: return PySet_GET_SIZE(value);
        default: return -1;
    }
}
SP_EXPORT PyObject *sp_item(PyObject *value, Py_ssize_t index) {
    return Py_NewRef(PyList_CheckExact(value) ? PyList_GET_ITEM(value, index) : PyTuple_GET_ITEM(value, index));
}
SP_EXPORT int sp_dict_next(PyObject *value, Py_ssize_t *position, PyObject **key, PyObject **item) {
    return PyDict_Next(value, position, key, item);
}
SP_EXPORT int sp_set_next(PyObject *value, Py_ssize_t *position, PyObject **item) {
    Py_hash_t hash;
    return _PySet_NextEntry(value, position, item, &hash);
}
SP_EXPORT PyObject *sp_none(void) { return Py_NewRef(Py_None); }
SP_EXPORT PyObject *sp_new_bool(int value) { return PyBool_FromLong(value); }
SP_EXPORT PyObject *sp_new_float(double value) { return PyFloat_FromDouble(value); }
SP_EXPORT PyObject *sp_new_int(const char *value) { return PyLong_FromString(value, NULL, 10); }
SP_EXPORT PyObject *sp_new_text16(const uint16_t *units, Py_ssize_t length) {
    if (length < 0 || length > 8 * 1024 * 1024) { PyErr_SetString(PyExc_ValueError, "Python string unit limit"); return NULL; }
    if (!length) return PyUnicode_New(0, 0);
    size_t bytes = 0;
    Py_ssize_t count = 0;
    for (Py_ssize_t i = 0; i < length; i++) {
        Py_UCS4 c = units[i];
        if (c >= 0xd800 && c <= 0xdbff && i + 1 < length && units[i + 1] >= 0xdc00 && units[i + 1] <= 0xdfff) c = 0x10000 + ((c - 0xd800) << 10) + (units[++i] - 0xdc00);
        bytes += utf8_width(c); count++;
        if (bytes > 8 * 1024 * 1024) { PyErr_SetString(PyExc_ValueError, "Python string byte limit"); return NULL; }
    }
    Py_UCS4 *data = PyMem_Malloc((size_t)count * sizeof(Py_UCS4));
    if (!data) return PyErr_NoMemory();
    Py_ssize_t next = 0;
    for (Py_ssize_t i = 0; i < length; i++) {
        Py_UCS4 c = units[i];
        if (c >= 0xd800 && c <= 0xdbff && i + 1 < length && units[i + 1] >= 0xdc00 && units[i + 1] <= 0xdfff) c = 0x10000 + ((c - 0xd800) << 10) + (units[++i] - 0xdc00);
        data[next++] = c;
    }
    PyObject *result = PyUnicode_FromKindAndData(PyUnicode_4BYTE_KIND, data, count);
    PyMem_Free(data);
    return result;
}
SP_EXPORT PyObject *sp_new_list(Py_ssize_t length) { return PyList_New(length); }
SP_EXPORT PyObject *sp_new_tuple(Py_ssize_t length) { return PyTuple_New(length); }
SP_EXPORT PyObject *sp_new_dict(void) { return PyDict_New(); }
SP_EXPORT int sp_set_item(PyObject *container, Py_ssize_t index, PyObject *value) {
    Py_INCREF(value);
    return PyList_CheckExact(container) ? PyList_SetItem(container, index, value) : PyTuple_SetItem(container, index, value);
}
SP_EXPORT int sp_dict_set(PyObject *container, PyObject *key, PyObject *value) { return PyDict_SetItem(container, key, value); }
