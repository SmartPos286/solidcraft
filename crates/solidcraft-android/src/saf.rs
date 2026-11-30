//! Storage Access Framework bridge for Android.
//!
//! SAF returns `content://` URIs rather than filesystem paths. Opened documents are copied to
//! the app's private files directory; saves retain their URI and are written back by Java.

use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

use jni::objects::{Global, JObject, JString};
use jni::refs::Reference;
use jni::sys::{JNI_FALSE, JNI_TRUE, jint, jobject};
use jni::{EnvUnowned, JValue, JavaVM, jni_sig, jni_str};
use winit::platform::android::activity::AndroidApp;

use solidcraft_ui_egui::FilePickerFuture;

const CACHE_SUBDIR: &str = "solidcraft/saf";
const FIRST_REQUEST_CODE: u32 = 1000;
const REQUEST_CODE_COUNT: u32 = 0x7fff - FIRST_REQUEST_CODE + 1;

static NEXT_REQUEST_CODE: AtomicU32 = AtomicU32::new(0);
static PENDING: OnceLock<Mutex<HashMap<u32, Arc<PickSlot>>>> = OnceLock::new();
static PERSIST_PENDING: OnceLock<Mutex<HashMap<u32, Sender<Result<(), String>>>>> = OnceLock::new();
static URI_MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn pending() -> &'static Mutex<HashMap<u32, Arc<PickSlot>>> {
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn persist_pending() -> &'static Mutex<HashMap<u32, Sender<Result<(), String>>>> {
    PERSIST_PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn uri_map() -> &'static Mutex<HashMap<String, String>> {
    URI_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct PickSlot {
    result: Mutex<Option<Option<String>>>,
    waker: Mutex<Option<Waker>>,
}

impl PickSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(None),
            waker: Mutex::new(None),
        })
    }

    fn set_result(&self, result: Option<String>) {
        *lock(&self.result) = Some(result);
        if let Some(waker) = lock(&self.waker).take() {
            waker.wake();
        }
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<Option<String>> {
        let mut result = lock(&self.result);
        if let Some(result) = result.take() {
            return Poll::Ready(result);
        }
        *lock(&self.waker) = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct PickFuture {
    slot: Arc<PickSlot>,
}

impl Future for PickFuture {
    type Output = Option<String>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.slot.poll(cx)
    }
}

fn allocate_request_code() -> Option<u32> {
    for _ in 0..REQUEST_CODE_COUNT {
        let request_code = FIRST_REQUEST_CODE
            + NEXT_REQUEST_CODE.fetch_add(1, Ordering::Relaxed) % REQUEST_CODE_COUNT;
        if !lock(pending()).contains_key(&request_code)
            && !lock(persist_pending()).contains_key(&request_code)
        {
            return Some(request_code);
        }
    }
    None
}

fn insert_pending(request_code: u32, slot: Arc<PickSlot>) {
    lock(pending()).insert(request_code, slot);
}

fn remove_pending(request_code: u32) -> Option<Arc<PickSlot>> {
    lock(pending()).remove(&request_code)
}

fn internal_dir(app: &AndroidApp) -> Result<PathBuf, String> {
    app.internal_data_path()
        .map(|path| path.join(CACHE_SUBDIR))
        .ok_or_else(|| "Android did not provide an internal files directory".to_string())
}

fn stage_path(app: &AndroidApp, name: &str, request_code: u32) -> Result<String, String> {
    let dir = internal_dir(app)?.join(format!("save-{request_code}"));
    std::fs::create_dir_all(&dir).map_err(|error| format!("create SAF staging directory: {error}"))?;
    let file_name = Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("SolidCraft.sc");
    Ok(dir.join(file_name).to_string_lossy().into_owned())
}

fn remember_uri(path: &str, uri: &str) {
    lock(uri_map()).insert(path.to_string(), uri.to_string());
}

fn lookup_uri(path: &str) -> Option<String> {
    lock(uri_map()).get(path).cloned()
}

#[allow(unsafe_code)]
fn launch_picker(
    app: Arc<AndroidApp>,
    request_code: u32,
    save: bool,
    title: String,
    slot: Arc<PickSlot>,
) {
    let java_app = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        let vm = unsafe { JavaVM::from_raw(java_app.vm_as_ptr() as *mut jni::sys::JavaVM) };
        let result = vm.attach_current_thread_for_scope(|env| -> jni::errors::Result<()> {
            let raw_activity = java_app.activity_as_ptr() as jobject;
            let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw_activity)? };
            let title = JString::from_str(env, &title)?;
            let arguments = [
                JValue::Int(request_code as jint),
                JValue::Bool(if save { JNI_TRUE } else { JNI_FALSE }),
                JValue::Object(title.as_ref()),
            ];
            env.call_method(
                activity.as_ref(),
                jni_str!("launchSafPicker"),
                jni_sig!("(IZLjava/lang/String;)V"),
                &arguments,
            )?;
            Ok(())
        });
        if let Err(error) = result {
            solidcraft_engine::note!("SolidCraft Android: could not launch SAF picker: {error}");
            remove_pending(request_code);
            slot.set_result(None);
        }
    }));
}

#[allow(unsafe_code)]
fn launch_write(
    app: Arc<AndroidApp>,
    request_code: u32,
    uri: String,
    path: String,
) {
    let java_app = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        let vm = unsafe { JavaVM::from_raw(java_app.vm_as_ptr() as *mut jni::sys::JavaVM) };
        let result = vm.attach_current_thread_for_scope(|env| -> jni::errors::Result<()> {
            let raw_activity = java_app.activity_as_ptr() as jobject;
            let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw_activity)? };
            let uri = JString::from_str(env, &uri)?;
            let path = JString::from_str(env, &path)?;
            let arguments = [
                JValue::Int(request_code as jint),
                JValue::Object(uri.as_ref()),
                JValue::Object(path.as_ref()),
            ];
            env.call_method(
                activity.as_ref(),
                jni_str!("writeSafUriFromFile"),
                jni_sig!("(ILjava/lang/String;Ljava/lang/String;)V"),
                &arguments,
            )?;
            Ok(())
        });
        if let Err(error) = result {
            let message = format!("could not start SAF save: {error}");
            solidcraft_engine::note!("SolidCraft Android: {message}");
            if let Some(sender) = lock(persist_pending()).remove(&request_code) {
                let _ = sender.send(Err(message));
            }
        }
    }));
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_solidcraft_app_SolidCraftActivity_nativeOnPickerResult<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _activity: JObject<'caller>,
    request_code: jint,
    result: JString<'caller>,
    source_uri: JString<'caller>,
) {
    let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
        let Ok(request_code) = u32::try_from(request_code) else {
            return Ok(());
        };
        let result = if result.is_null() {
            None
        } else {
            let path = result.to_string();
            (!path.is_empty()).then_some(path)
        };
        let source_uri = if source_uri.is_null() {
            None
        } else {
            let uri = source_uri.to_string();
            (!uri.is_empty()).then_some(uri)
        };
        if let (Some(path), Some(uri)) = (&result, source_uri) {
            remember_uri(path, &uri);
        }
        if let Some(slot) = remove_pending(request_code) {
            slot.set_result(result);
        }
        Ok(())
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_solidcraft_app_SolidCraftActivity_nativeOnPersistResult<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _activity: JObject<'caller>,
    request_code: jint,
    error: JString<'caller>,
) {
    let outcome = unowned_env.with_env(|_env| -> jni::errors::Result<()> {
        let Ok(request_code) = u32::try_from(request_code) else {
            return Ok(());
        };
        let result = if error.is_null() {
            Ok(())
        } else {
            Err(error.to_string())
        };
        if let Some(sender) = lock(persist_pending()).remove(&request_code) {
            let _ = sender.send(result);
        }
        Ok(())
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

fn open_picker(app: Arc<AndroidApp>) -> FilePickerFuture {
    Box::pin(async move {
        let Some(request_code) = allocate_request_code() else {
            solidcraft_engine::note!("SolidCraft Android: all SAF request slots are busy");
            return None;
        };
        let slot = PickSlot::new();
        insert_pending(request_code, slot.clone());
        launch_picker(app, request_code, false, String::new(), slot.clone());
        PickFuture { slot }.await
    })
}

fn save_picker(app: Arc<AndroidApp>, name: &str) -> FilePickerFuture {
    let name = name.to_string();
    Box::pin(async move {
        let Some(request_code) = allocate_request_code() else {
            solidcraft_engine::note!("SolidCraft Android: all SAF request slots are busy");
            return None;
        };
        let slot = PickSlot::new();
        insert_pending(request_code, slot.clone());
        launch_picker(app.clone(), request_code, true, name.clone(), slot.clone());
        let Some(uri) = (PickFuture { slot }).await else {
            return None;
        };
        match stage_path(&app, &name, request_code) {
            Ok(path) => {
                remember_uri(&path, &uri);
                Some(path)
            }
            Err(error) => {
                solidcraft_engine::note!("SolidCraft Android: could not stage SAF save: {error}");
                None
            }
        }
    })
}

fn persist_design(app: Arc<AndroidApp>, path: String, bytes: Vec<u8>) -> Receiver<Result<(), String>> {
    let (sender, receiver) = mpsc::channel();
    let failure_sender = sender.clone();
    let worker = std::thread::Builder::new()
        .name("android-saf-save".into())
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                let uri = lookup_uri(&path)
                    .ok_or_else(|| format!("no remembered SAF URI for {path}"))?;
                let request_code = allocate_request_code()
                    .ok_or_else(|| "all SAF request slots are busy".to_string())?;
                let dir = internal_dir(&app)?;
                std::fs::create_dir_all(&dir)
                    .map_err(|error| format!("create SAF staging directory: {error}"))?;
                let transfer_path = dir.join(format!("save-{request_code}.tmp"));
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&transfer_path)
                    .map_err(|error| format!("create SAF transfer file: {error}"))?;
                let write_result = file
                    .write_all(&bytes)
                    .map_err(|error| format!("write SAF transfer file: {error}"))
                    .and_then(|()| {
                        file.sync_all()
                            .map_err(|error| format!("flush SAF transfer file: {error}"))
                    });
                drop(file);
                if let Err(error) = write_result {
                    let _ = std::fs::remove_file(&transfer_path);
                    return Err(error);
                }

                let (callback_sender, callback_receiver) = mpsc::channel();
                lock(persist_pending()).insert(request_code, callback_sender);
                launch_write(
                    app.clone(),
                    request_code,
                    uri,
                    transfer_path.to_string_lossy().into_owned(),
                );
                let write_result = callback_receiver
                    .recv()
                    .map_err(|_| "SAF save callback stopped".to_string())?;
                if let Err(error) = std::fs::remove_file(&transfer_path) {
                    solidcraft_engine::note!(
                        "SolidCraft Android: could not remove SAF transfer file {}: {error}",
                        transfer_path.display()
                    );
                }
                write_result
            })();
            let _ = sender.send(result);
        });
    if let Err(error) = worker {
        let _ = failure_sender.send(Err(format!("start SAF save worker: {error}")));
    }
    receiver
}

pub fn services(app: &AndroidApp) -> solidcraft_ui_egui::Services {
    let app = Arc::new(app.clone());
    let open_app = app.clone();
    let save_app = app.clone();
    let file_app = app.clone();
    let persist_app = app;

    solidcraft_ui_egui::Services {
        pick_open: Some(Box::new(move |_extensions| open_picker(open_app.clone()))),
        pick_save: Some(Box::new(move |name, _extensions| save_picker(save_app.clone(), name))),
        pick_file: Some(Box::new(move |_label, _extensions| open_picker(file_app.clone()))),
        persist_design: Some(Box::new(move |path, bytes| {
            persist_design(persist_app.clone(), path, bytes)
        })),
        ..Default::default()
    }
}
