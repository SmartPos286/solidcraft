//! Storage Access Framework bridge for Android.
//!
//! Open and save designs through Android's Storage Access Framework (SAF). SAF returns
//! `content://` URIs rather than filesystem paths, so the bridge copies content to/from the
//! app's cache directory and presents real paths to the rest of the app.
//!
//! The activity-result listener is registered once in `android_main` and resolves pending
//! pick requests by request code.

use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Mutex};
use std::task::{Context, Poll, Waker};

use jni::JNIEnv;
use jni::objects::{JObject, JString, JValue};
use jni::sys::jint;

use winit::platform::android::activity::AndroidApp;

use solidcraft_ui_egui::file_picker::FilePickerFuture;
use solidcraft_ui_egui::save_job::PersistDesign;

/// The directory under the app's cache dir where SAF-copied files are staged.
const CACHE_SUBDIR: &str = "solidcraft/saf";

/// `Activity.RESULT_OK`.
const RESULT_OK: i32 = -1;

/// Next request code for SAF picker intents.
static NEXT_REQUEST_CODE: OnceLock<Mutex<u32>> = OnceLock::new();

/// Pending pick requests, keyed by request code.
static PENDING: OnceLock<Mutex<HashMap<u32, Arc<PickSlot>>>> = OnceLock::new();

/// Remembered `content://` URI for each staged cache path, so `persist_design` can write back.
static URI_MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// A slot that holds a pick result and a waker so the polling future can be notified.
struct PickSlot {
    result: Mutex<Option<Option<String>>>,
    waker: Mutex<Option<Waker>>,
}

impl PickSlot {
    fn new() -> Arc<Self> {
        Arc::new(PickSlot {
            result: Mutex::new(None),
            waker: Mutex::new(None),
        })
    }

    fn set_result(&self, result: Option<String>) {
        *self.result.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        if let Some(waker) = self.waker.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            waker.wake();
        }
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<Option<String>> {
        if let Some(result) = self.result.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            return Poll::Ready(result);
        }
        *self.waker.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// A future that resolves when the SAF picker answers.
struct PickFuture {
    slot: Arc<PickSlot>,
}

impl Future for PickFuture {
    type Output = Option<String>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.slot.poll(cx)
    }
}

/// Ensure the static maps are initialised.
fn init() {
    let _ = NEXT_REQUEST_CODE.set(Mutex::new(1000));
    let _ = PENDING.set(Mutex::new(HashMap::new()));
    let _ = URI_MAP.set(Mutex::new(HashMap::new()));
}

fn insert_pending(request_code: u32, slot: Arc<PickSlot>) {
    if let Some(pending) = PENDING.get() {
        pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_code, slot);
    }
}

fn remove_pending(request_code: u32) -> Option<Arc<PickSlot>> {
    PENDING.get().and_then(|pending| {
        pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&request_code)
    })
}

/// Allocate a unique request code.
fn next_request_code() -> u32 {
    init();
    if let Some(counter) = NEXT_REQUEST_CODE.get() {
        match counter.lock() {
            Ok(mut value) => {
                let code = *value;
                *value = value.wrapping_add(1);
                code
            }
            Err(poisoned) => {
                let mut value = poisoned.into_inner();
                let code = *value;
                *value = value.wrapping_add(1);
                code
            }
        }
    } else {
        1000
    }
}

/// The app's cache directory, as a `PathBuf`.
fn cache_dir(app: &AndroidApp) -> std::path::PathBuf {
    app.internal_data_path().join(CACHE_SUBDIR)
}

/// The staged cache file for a given path.
fn stage_path(app: &AndroidApp, path: &str) -> std::path::PathBuf {
    let dir = cache_dir(app);
    let _ = std::fs::create_dir_all(&dir);
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("saf-transfer");
    dir.join(name)
}

/// Start an activity-for-result picker intent on the UI thread.
fn start_picker(env: &mut JNIEnv, context: JObject, action: &str, request_code: u32, title: Option<&str>) -> jni::Result<()> {
    let intent_class = env.find_class("android/content/Intent")?;
    let intent_ctor = env.get_method_id(intent_class, "<init>", "(Ljava/lang/String;)V")?;
    let action_jstr = env.new_string(action)?;
    let intent = env.new_object(intent_class, intent_ctor, &[JValue::from(action_jstr)])?;

    if action == "android.intent.action.OPEN_DOCUMENT" {
        let add_category = env.get_method_id(intent_class, "addCategory", "(Ljava/lang/String;)Landroid/content/Intent;")?;
        let category = env.new_string("android.intent.category.OPENABLE")?;
        env.call_method(intent, add_category, &[JValue::from(category)])?;
    }

    let set_type = env.get_method_id(intent_class, "setType", "(Ljava/lang/String;)Landroid/content/Intent;")?;
    let type_jstr = env.new_string("*/*")?;
    env.call_method(intent, set_type, &[JValue::from(type_jstr)])?;

    if let Some(title) = title {
        let put_extra = env.get_method_id(intent_class, "putExtra", "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;")?;
        let title_jstr = env.new_string(title)?;
        let extra_title = env.new_string("android.intent.extra.TITLE")?;
        env.call_method(intent, put_extra, &[JValue::from(extra_title), JValue::from(title_jstr)])?;
    }

    // `context.startActivityForResult` on `Context`.
    let context_class = env.get_object_class(context)?;
    let start_method = env.get_method_id(context_class, "startActivityForResult", "(Landroid/content/Intent;I)V")?;
    env.call_method(context, start_method, &[JValue::from(intent), JValue::from(request_code as jint)])?;

    Ok(())
}

/// Resolve a `content://` URI to a cache file (open).
fn copy_uri_to_cache(env: &mut JNIEnv, context: JObject, uri_str: &str, dest: &std::path::Path) -> Result<(), String> {
    let uri_class = env.find_class("android/net/Uri")?;
    let parse_method = env.get_static_method_id(uri_class, "parse", "(Ljava/lang/String;)Landroid/net/Uri;")?;
    let uri_jstr = env.new_string(uri_str)?;
    let uri = env.call_static_method(uri_class, parse_method, &[JValue::from(uri_jstr)])?.l()?;

    let resolver_class = env.find_class("android/content/ContentResolver")?;
    let open_input = env.get_method_id(resolver_class, "openInputStream", "(Landroid/net/Uri;)Ljava/io/InputStream;")?;
    let context_class = env.get_object_class(context)?;
    let get_resolver = env.get_method_id(context_class, "getContentResolver", "()Landroid/content/ContentResolver;")?;
    let resolver = env.call_method(context, get_resolver, &[])?.l()?;
    let input = env.call_method(resolver, open_input, &[JValue::from(uri)])?.l()?;

    let input_stream_class = env.find_class("java/io/InputStream")?;
    let read_method = env.get_method_id(input_stream_class, "read", "([B)I")?;
    let close_method = env.get_method_id(input_stream_class, "close", "()V")?;

    let mut file = std::fs::File::create(dest).map_err(|e| format!("create cache file: {e}"))?;
    let mut buffer = [0u8; 8192];
    loop {
        let n = env.call_method(input, read_method, &[JValue::from(&mut buffer)])?.i()?;
        if n <= 0 {
            break;
        }
        file.write_all(&buffer[..n as usize]).map_err(|e| format!("write cache file: {e}"))?;
    }
    let _ = env.call_method(input, close_method, &[]);
    Ok(())
}

/// Write bytes to a remembered `content://` URI (save).
fn write_cache_to_uri(env: &mut JNIEnv, context: JObject, uri_str: &str, bytes: &[u8]) -> Result<(), String> {
    let uri_class = env.find_class("android/net/Uri")?;
    let parse_method = env.get_static_method_id(uri_class, "parse", "(Ljava/lang/String;)Landroid/net/Uri;")?;
    let uri_jstr = env.new_string(uri_str)?;
    let uri = env.call_static_method(uri_class, parse_method, &[JValue::from(uri_jstr)])?.l()?;

    let resolver_class = env.find_class("android/content/ContentResolver")?;
    let open_output = env.get_method_id(resolver_class, "openOutputStream", "(Landroid/net/Uri;)Ljava/io/OutputStream;")?;
    let context_class = env.get_object_class(context)?;
    let get_resolver = env.get_method_id(context_class, "getContentResolver", "()Landroid/content/ContentResolver;")?;
    let resolver = env.call_method(context, get_resolver, &[])?.l()?;
    let output = env.call_method(resolver, open_output, &[JValue::from(uri)])?.l()?;

    let output_stream_class = env.find_class("java/io/OutputStream")?;
    let write_method = env.get_method_id(output_stream_class, "write", "([B)V")?;
    let flush_method = env.get_method_id(output_stream_class, "flush", "()V")?;
    let close_method = env.get_method_id(output_stream_class, "close", "()V")?;

    env.call_method(output, write_method, &[JValue::from(bytes)])?;
    env.call_method(output, flush_method, &[])?;
    let _ = env.call_method(output, close_method, &[]);
    Ok(())
}

/// Extract the `content://` URI string from an activity-result intent's data.
fn intent_data_uri(env: &mut JNIEnv, intent: JObject) -> Result<Option<String>, String> {
    let intent_class = env.get_object_class(intent)?;
    let get_data = env.get_method_id(intent_class, "getData", "()Landroid/net/Uri;")?;
    let uri = env.call_method(intent, get_data, &[])?.l()?;
    if uri.is_null() {
        return Ok(None);
    }
    let uri_class = env.find_class("android/net/Uri")?;
    let to_string = env.get_method_id(uri_class, "toString", "()Ljava/lang/String;")?;
    let uri_str_j = env.call_method(uri, to_string, &[])?.l()?;
    let uri_str: String = env.get_string(JString::from(uri_str_j))?.into();
    Ok(Some(uri_str))
}

/// Remember a URI for a staged path so `persist_design` can write back to it.
fn remember_uri(path: &str, uri: &str) {
    if let Some(map) = URI_MAP.get() {
        map.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path.to_string(), uri.to_string());
    }
}

/// Look up a remembered URI for a path.
fn lookup_uri(path: &str) -> Option<String> {
    URI_MAP.get().and_then(|map| {
        map.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .cloned()
    })
}

/// Remove a remembered URI after the write completes.
fn forget_uri(path: &str) {
    if let Some(map) = URI_MAP.get() {
        map.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path);
    }
}

/// Register the activity-result listener once.
pub fn register_activity_result_listener(app: &AndroidApp) {
    init();
    let app = Arc::new(app.clone());
    app.add_activity_result_listener(Box::new(move |request_code, result_code, data| {
        let app = app.clone();
        app.run_on_ui_thread(Box::new(move || {
            let activity = app.activity();
            let mut env = activity.env();
            let context = activity.context();

            let resolve = |slot: Arc<PickSlot>, result: Option<String>| {
                slot.set_result(result);
            };

            if result_code != RESULT_OK {
                if let Some(slot) = remove_pending(request_code) {
                    resolve(slot, None);
                }
                return;
            }

            let Some(data) = data else {
                if let Some(slot) = remove_pending(request_code) {
                    resolve(slot, None);
                }
                return;
            };

            let uri_str = match intent_data_uri(&mut env, data) {
                Ok(Some(u)) => u,
                _ => {
                    if let Some(slot) = remove_pending(request_code) {
                        resolve(slot, None);
                    }
                    return;
                }
            };

            if let Some(slot) = remove_pending(request_code) {
                resolve(slot, Some(uri_str.clone()));
            }
        }));
    }));
}

/// Build the host `Services` for SAF-based open/save.
pub fn services(app: &AndroidApp) -> solidcraft_ui_egui::Services {
    let app = Arc::new(app.clone());

    let pick_open = move |_extensions: &[&str]| {
        let app = app.clone();
        Box::pin(async move {
            let request_code = next_request_code();
            let slot = PickSlot::new();
            insert_pending(request_code, slot.clone());
            app.run_on_ui_thread(Box::new(move || {
                let activity = app.activity();
                let mut env = activity.env();
                if let Err(_) = start_picker(&mut env, activity.context(), "android.intent.action.OPEN_DOCUMENT", request_code, None) {
                    slot.set_result(None);
                }
            }));
            PickFuture { slot }.await
        })
    };

    let pick_save = move |name: &str, _extensions: &[&str]| {
        let app = app.clone();
        let name = name.to_string();
        let staged = stage_path(app.as_ref(), &name);
        Box::pin(async move {
            let request_code = next_request_code();
            let slot = PickSlot::new();
            insert_pending(request_code, slot.clone());
            let staged_clone = staged.clone();
            app.run_on_ui_thread(Box::new(move || {
                let activity = app.activity();
                let mut env = activity.env();
                if let Err(_) = start_picker(&mut env, activity.context(), "android.intent.action.CREATE_DOCUMENT", request_code, Some(&name)) {
                    slot.set_result(None);
                }
            }));
            let uri = PickFuture { slot }.await;
            match uri {
                Some(uri_str) => {
                    remember_uri(staged_clone.to_str().unwrap_or(""), &uri_str);
                    Some(staged_clone.to_string_lossy().into_owned())
                }
                None => None,
            }
        })
    };

    let persist_design = move |path: String, bytes: Vec<u8>| {
        let app = app.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let activity = app.activity();
                let mut env = activity.env();
                let context = activity.context();
                let uri = lookup_uri(&path).ok_or_else(|| format!("no remembered URI for {path}"))?;
                write_cache_to_uri(&mut env, context, &uri, &bytes)?;
                Ok(())
            })();
            let _ = tx.send(result);
            forget_uri(&path);
        });
        rx
    };

    let pick_file = move |_label: &str, _extensions: &[&str]| {
        let app = app.clone();
        Box::pin(async move {
            let request_code = next_request_code();
            let slot = PickSlot::new();
            insert_pending(request_code, slot.clone());
            app.run_on_ui_thread(Box::new(move || {
                let activity = app.activity();
                let mut env = activity.env();
                if let Err(_) = start_picker(&mut env, activity.context(), "android.intent.action.OPEN_DOCUMENT", request_code, None) {
                    slot.set_result(None);
                }
            }));
            PickFuture { slot }.await
        })
    };

    solidcraft_ui_egui::Services {
        pick_open: Some(Box::new(pick_open)),
        pick_save: Some(Box::new(pick_save)),
        pick_file: Some(Box::new(pick_file)),
        persist_design: Some(Box::new(persist_design)),
        ..Default::default()
    }
}
