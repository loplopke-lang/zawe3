//! Minimal JVMTI FFI — GetLoadedClasses / GetClassSignature / Deallocate.
//!
//! `jvmtiEnv` is a pointer to a struct whose first field is the function table.
//! JNI local refs from GetLoadedClasses are deleted after we promote a match to a
//! global ref; callers own that `GlobalRef` for the cache lifetime.

use jni::objects::{GlobalRef, JClass, JObject};
use jni::sys::{jclass, jint};
use jni::JNIEnv;
use std::ffi::{c_char, c_void, CStr};
use std::ptr;

/// JVMTI version 1.2 (`JVMTI_VERSION_1_2` in jvmti.h).
pub const JVMTI_VERSION_1_2: jint = 0x3001_0200;
pub const JVMTI_ERROR_NONE: jint = 0;

/// Opaque JVMTI environment (`struct jvmtiEnv_` — first field is `functions`).
#[repr(C)]
pub struct JvmtiEnv {
    functions: *const *mut c_void,
}

// Function numbers from OpenJDK jvmti.h (1-based); vtable index = number - 1.
const IDX_DEALLOCATE: usize = 46; // 47
const IDX_GET_CLASS_SIGNATURE: usize = 47; // 48
const IDX_GET_LOADED_CLASSES: usize = 77; // 78

type DeallocateFn =
    unsafe extern "system" fn(env: *mut JvmtiEnv, mem: *mut u8) -> jint;
type GetClassSignatureFn = unsafe extern "system" fn(
    env: *mut JvmtiEnv,
    klass: jclass,
    signature_ptr: *mut *mut c_char,
    generic_ptr: *mut *mut c_char,
) -> jint;
type GetLoadedClassesFn = unsafe extern "system" fn(
    env: *mut JvmtiEnv,
    class_count_ptr: *mut jint,
    classes_ptr: *mut *mut jclass,
) -> jint;

unsafe fn vtable_fn<T: Copy>(jvmti: *mut JvmtiEnv, index: usize) -> Option<T> {
    if jvmti.is_null() {
        return None;
    }
    let funcs = (*jvmti).functions;
    if funcs.is_null() {
        return None;
    }
    let f = *funcs.add(index);
    if f.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy(&f))
}

/// Find a loaded class by binary name (`net/minecraft/...`) and return a global ref.
pub fn find_loaded(env: &mut JNIEnv, jvmti: *mut JvmtiEnv, binary: &str) -> Option<GlobalRef> {
    if jvmti.is_null() {
        return None;
    }
    let want = format!("L{binary};");
    let get_loaded: GetLoadedClassesFn = unsafe { vtable_fn(jvmti, IDX_GET_LOADED_CLASSES)? };
    let get_sig: GetClassSignatureFn = unsafe { vtable_fn(jvmti, IDX_GET_CLASS_SIGNATURE)? };
    let dealloc: DeallocateFn = unsafe { vtable_fn(jvmti, IDX_DEALLOCATE)? };

    let mut n: jint = 0;
    let mut classes: *mut jclass = ptr::null_mut();
    let rc = unsafe { get_loaded(jvmti, &mut n, &mut classes) };
    if rc != JVMTI_ERROR_NONE || classes.is_null() || n <= 0 {
        return None;
    }

    let mut found: Option<GlobalRef> = None;
    for i in 0..n {
        let cls = unsafe { *classes.add(i as usize) };
        let mut sig: *mut c_char = ptr::null_mut();
        let mut gen: *mut c_char = ptr::null_mut();
        let src = unsafe { get_sig(jvmti, cls, &mut sig, &mut gen) };
        if src == JVMTI_ERROR_NONE {
            if found.is_none() && !sig.is_null() {
                let s = unsafe { CStr::from_ptr(sig) };
                if s.to_bytes() == want.as_bytes() {
                    let local = unsafe { JClass::from_raw(cls) };
                    found = env.new_global_ref(&local).ok();
                }
            }
            if !sig.is_null() {
                unsafe {
                    dealloc(jvmti, sig as *mut u8);
                }
            }
            if !gen.is_null() {
                unsafe {
                    dealloc(jvmti, gen as *mut u8);
                }
            }
        }
    }

    for i in 0..n {
        let cls = unsafe { *classes.add(i as usize) };
        if !cls.is_null() {
            let obj = unsafe { JObject::from_raw(cls) };
            let _ = env.delete_local_ref(obj);
        }
    }
    unsafe {
        dealloc(jvmti, classes as *mut u8);
    }
    found
}
