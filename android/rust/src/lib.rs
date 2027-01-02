//! QR Share Remote for Android — native viewer core.
//!
//! Networking, NAT traversal and end-to-end encryption are the *same source files* as the
//! Windows app (`src/remote/*`). The phone only differs in how video is shown: completed
//! H.264 access units are handed to Java, which decodes them on the phone's hardware decoder
//! (MediaCodec) straight onto a Surface.

#![allow(dead_code)]

#[path = "../../../src/remote"]
mod remote {
    pub mod crypto;
    pub mod protocol;
    pub mod reliable;
    pub mod signaling;
    pub mod stun;
    pub mod transport;
    pub mod upnp;
}

mod session;

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, JNI_TRUE};
use jni::JNIEnv;
use session::Session;

fn jstr(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(|v| v.into()).unwrap_or_default()
}

fn with_session<F: FnOnce(&Session)>(handle: jlong, f: F) {
    if handle != 0 {
        let s = unsafe { &*(handle as *const Session) };
        f(s);
    }
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_connect(
    mut env: JNIEnv,
    _cls: JClass,
    id9: JString,
    password: JString,
    server: JString,
    device_name: JString,
    max_width: jint,
    fps: jint,
    kbps: jint,
    english: jboolean,
    callback: JObject,
) -> jlong {
    let id9 = jstr(&mut env, &id9);
    let password = jstr(&mut env, &password);
    let server = jstr(&mut env, &server);
    let device_name = jstr(&mut env, &device_name);
    let vm = match env.get_java_vm() {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let cb = match env.new_global_ref(callback) {
        Ok(g) => g,
        Err(_) => return 0,
    };
    let s = Session::connect(
        vm,
        cb,
        id9,
        password,
        server,
        device_name,
        (0, max_width.clamp(-3840, 3840), fps.clamp(15, 60) as u8, kbps.clamp(0, 25000) as u16),
        english == JNI_TRUE,
    );
    Box::into_raw(Box::new(s)) as jlong
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_release(_env: JNIEnv, _cls: JClass, handle: jlong) {
    if handle != 0 {
        let s = unsafe { Box::from_raw(handle as *mut Session) };
        s.disconnect();
        drop(s);
    }
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_mouseMove(_env: JNIEnv, _cls: JClass, h: jlong, x: jint, y: jint) {
    with_session(h, |s| s.mouse_move(x.clamp(0, 65535) as u16, y.clamp(0, 65535) as u16));
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_mouseButton(
    _env: JNIEnv,
    _cls: JClass,
    h: jlong,
    button: jint,
    down: jboolean,
    x: jint,
    y: jint,
) {
    with_session(h, |s| {
        s.mouse_button(button as u8, down == JNI_TRUE, x.clamp(0, 65535) as u16, y.clamp(0, 65535) as u16)
    });
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_mouseWheel(_env: JNIEnv, _cls: JClass, h: jlong, dx: jint, dy: jint) {
    with_session(h, |s| s.mouse_wheel(dx.clamp(-1200, 1200) as i16, dy.clamp(-1200, 1200) as i16));
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_key(
    _env: JNIEnv,
    _cls: JClass,
    h: jlong,
    vk: jint,
    up: jboolean,
    extended: jboolean,
) {
    with_session(h, |s| s.key(vk as u16, up == JNI_TRUE, extended == JNI_TRUE));
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_text(mut env: JNIEnv, _cls: JClass, h: jlong, text: JString) {
    let t = jstr(&mut env, &text);
    with_session(h, |s| s.text(&t));
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_config(
    _env: JNIEnv,
    _cls: JClass,
    h: jlong,
    monitor: jint,
    max_width: jint,
    fps: jint,
    kbps: jint,
) {
    with_session(h, |s| {
        s.config(
            monitor as i8,
            max_width.clamp(-3840, 3840),
            fps.clamp(15, 60) as u8,
            kbps.clamp(0, 25000) as u16,
        )
    });
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_special(_env: JNIEnv, _cls: JClass, h: jlong, action: jint) {
    with_session(h, |s| s.special(action as u8));
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_pushClipboard(mut env: JNIEnv, _cls: JClass, h: jlong, text: JString) {
    let t = jstr(&mut env, &text);
    with_session(h, |s| s.push_clipboard(&t));
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_pullClipboard(_env: JNIEnv, _cls: JClass, h: jlong) {
    with_session(h, |s| s.pull_clipboard());
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_requestKeyframe(_env: JNIEnv, _cls: JClass, h: jlong) {
    with_session(h, |s| s.request_keyframe());
}

#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_unconfirmed(_env: JNIEnv, _cls: JClass, h: jlong) -> jint {
    let mut n = -1;
    with_session(h, |s| n = s.unconfirmed());
    n
}

/// Parses "QR Share Remote ID: 362 099 574 | Pass: 135249" style text -> "id9\npass" (either may be empty).
#[no_mangle]
pub extern "system" fn Java_site_qrshare_remote_Native_parseCredentials<'a>(
    mut env: JNIEnv<'a>,
    _cls: JClass<'a>,
    raw: JString<'a>,
) -> JString<'a> {
    let r = jstr(&mut env, &raw);
    let (id, pass) = session::parse_smart_credentials(&r);
    let out = format!("{}\n{}", id.unwrap_or_default(), pass.unwrap_or_default());
    env.new_string(out).unwrap_or_else(|_| JString::default())
}
