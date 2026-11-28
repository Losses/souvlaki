#![cfg(target_os = "macos")]

//! Publication ordering of the macOS Now Playing backend, with controlled artwork completion.
//!
//! The runtime overrides report entry into the backend's snapshot and publication operations.
//! They also report attempts to enter a publication lock, if the backend has one. A racing
//! operation is therefore released after its competitor either publishes (an unsynchronized
//! backend) or waits for the publication lock (a synchronized backend), without a timing-based
//! guess or deadlocking the latter in an override.

mod now_playing_fixture;

use std::cell::Cell;
use std::ffi::CStr;
use std::fs;
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Condvar, Mutex, MutexGuard, Once};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use now_playing_fixture::PNG;
use objc::rc::autoreleasepool;
use objc::runtime::{
    Class, Imp, NO, Object, Sel, class_addMethod, class_getInstanceMethod,
    method_getImplementation, method_setImplementation, object_getClass,
};
use objc::{class, msg_send, sel, sel_impl};
use souvlaki::{MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};

const NONE: usize = 0;
const ARTWORK_BEFORE_METADATA: usize = 1;
const ARTWORK_THEN_PROGRESS: usize = 2;
const PROGRESS_THEN_ARTWORK: usize = 3;
const STALE_AFTER_GENERATION_CHECK: usize = 4;
const METADATA_AFTER_PROGRESS: usize = 5;

const IMAGE_GATE: usize = 0;
const METADATA_GATE: usize = 1;
const ARTWORK_READ_GATE: usize = 2;
const PROGRESS_READ_GATE: usize = 3;
const STALE_CENTER_GATE: usize = 4;
const GATE_COUNT: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    None,
    Metadata,
    Artwork,
    StaleArtwork,
    FreshArtwork,
    Progress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    ImageEntered(Role),
    ImageLoaded(Role),
    CenterEntered(Role),
    SnapshotRead(Role),
    PublishEntered(Role),
    Published(Role),
    LockAttempt(Role),
    Unlocked(Role),
}

struct Control {
    scenario: usize,
    sender: Option<Sender<Event>>,
    open: [bool; GATE_COUNT],
}

impl Control {
    const fn new() -> Self {
        Self {
            scenario: NONE,
            sender: None,
            open: [false; GATE_COUNT],
        }
    }
}

static CONTROL: Mutex<Control> = Mutex::new(Control::new());
static GATE_CHANGED: Condvar = Condvar::new();
static TEST_SERIALIZER: Mutex<()> = Mutex::new(());
static INSTALL_HOOKS: Once = Once::new();
static IMAGE_COUNT: AtomicUsize = AtomicUsize::new(0);

static DEFAULT_CENTER: AtomicUsize = AtomicUsize::new(0);
static NOW_PLAYING_INFO: AtomicUsize = AtomicUsize::new(0);
static SET_NOW_PLAYING_INFO: AtomicUsize = AtomicUsize::new(0);
static INIT_WITH_CONTENTS_OF_URL: AtomicUsize = AtomicUsize::new(0);
static NEW_LOCK: AtomicUsize = AtomicUsize::new(0);
static LOCK: AtomicUsize = AtomicUsize::new(0);
static UNLOCK: AtomicUsize = AtomicUsize::new(0);
static BACKEND_LOCK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static ROLE: Cell<Role> = const { Cell::new(Role::None) };
    static NATIVE_CALL_DEPTH: Cell<usize> = const { Cell::new(0) };
    static PUBLICATION_CALL: Cell<bool> = const { Cell::new(false) };
}

struct RoleReset(Role);

impl Drop for RoleReset {
    fn drop(&mut self) {
        ROLE.with(|role| role.set(self.0));
    }
}

fn with_role<T>(role: Role, run: impl FnOnce() -> T) -> T {
    let previous = ROLE.with(|current| current.replace(role));
    let _reset = RoleReset(previous);
    run()
}

fn role() -> Role {
    ROLE.with(Cell::get)
}

fn with_publication_call<T>(run: impl FnOnce() -> T) -> T {
    struct Reset(bool);

    impl Drop for Reset {
        fn drop(&mut self) {
            PUBLICATION_CALL.with(|call| call.set(self.0));
        }
    }

    let previous = PUBLICATION_CALL.with(|call| call.replace(true));
    let _reset = Reset(previous);
    run()
}

fn in_publication_call() -> bool {
    PUBLICATION_CALL.with(Cell::get)
}

struct NativeCall;

impl NativeCall {
    fn enter() -> Self {
        NATIVE_CALL_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for NativeCall {
    fn drop(&mut self) {
        NATIVE_CALL_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

fn in_native_call() -> bool {
    NATIVE_CALL_DEPTH.with(Cell::get) != 0
}

fn control() -> MutexGuard<'static, Control> {
    CONTROL.lock().unwrap_or_else(|error| error.into_inner())
}

fn scenario() -> usize {
    control().scenario
}

fn send(event: Event) {
    if let Some(sender) = &control().sender {
        let _ = sender.send(event);
    }
}

fn wait_at_gate(gate: usize) {
    let mut control = control();
    while control.scenario != NONE && !control.open[gate] {
        control = GATE_CHANGED
            .wait(control)
            .unwrap_or_else(|error| error.into_inner());
    }
}

fn open_gate(gate: usize) {
    control().open[gate] = true;
    GATE_CHANGED.notify_all();
}

struct Events {
    receiver: Receiver<Event>,
}

impl Events {
    fn wait(&mut self, expected: impl Fn(&Event) -> bool) -> Event {
        loop {
            let event = self
                .receiver
                .recv_timeout(Duration::from_secs(30))
                .expect("timed out waiting for a controlled publication event");
            if expected(&event) {
                return event;
            }
        }
    }
}

fn start(scenario: usize) -> Events {
    INSTALL_HOOKS.call_once(install_hooks);
    IMAGE_COUNT.store(0, Ordering::SeqCst);
    clear_now_playing();
    let (sender, receiver) = channel();
    *control() = Control {
        scenario,
        sender: Some(sender),
        open: [false; GATE_COUNT],
    };
    Events { receiver }
}

fn finish() {
    let mut control = control();
    control.scenario = NONE;
    control.sender = None;
    control.open = [true; GATE_COUNT];
    drop(control);
    GATE_CHANGED.notify_all();
    clear_now_playing();
}

unsafe fn replace_method(class: &Class, selector: Sel, original: &AtomicUsize, replacement: Imp) {
    unsafe {
        let method = class_getInstanceMethod(class, selector);
        assert!(
            !method.is_null(),
            "missing Objective-C method {:?}",
            selector
        );
        original.store(method_getImplementation(method) as usize, Ordering::SeqCst);
        method_setImplementation(method as *mut _, replacement);
    }
}

unsafe fn replace_lock_new() {
    unsafe {
        let lock_class = class!(NSLock);
        let metaclass = object_getClass(lock_class as *const Class as *const Object);
        let method = class_getInstanceMethod(metaclass, sel!(new));
        assert!(!method.is_null(), "missing +[NSLock new]");
        NEW_LOCK.store(method_getImplementation(method) as usize, Ordering::SeqCst);
        let replacement: Imp =
            std::mem::transmute(observed_new_lock as extern "C" fn(&Class, Sel) -> *mut Object);
        if class_addMethod(
            metaclass as *mut Class,
            sel!(new),
            replacement,
            c"@@:".as_ptr(),
        ) == NO
        {
            method_setImplementation(method as *mut _, replacement);
        }
    }
}

fn install_hooks() {
    unsafe {
        let center = class!(MPNowPlayingInfoCenter);
        let metaclass = object_getClass(center as *const Class as *const Object);
        replace_method(
            &*metaclass,
            sel!(defaultCenter),
            &DEFAULT_CENTER,
            std::mem::transmute::<extern "C" fn(&Class, Sel) -> *mut Object, Imp>(
                observed_default_center,
            ),
        );
        replace_method(
            center,
            sel!(nowPlayingInfo),
            &NOW_PLAYING_INFO,
            std::mem::transmute::<extern "C" fn(*mut Object, Sel) -> *mut Object, Imp>(
                observed_now_playing_info,
            ),
        );
        replace_method(
            center,
            sel!(setNowPlayingInfo:),
            &SET_NOW_PLAYING_INFO,
            std::mem::transmute::<extern "C" fn(*mut Object, Sel, *mut Object), Imp>(
                observed_set_now_playing_info,
            ),
        );
        replace_method(
            class!(NSImage),
            sel!(initWithContentsOfURL:),
            &INIT_WITH_CONTENTS_OF_URL,
            std::mem::transmute::<extern "C" fn(*mut Object, Sel, *mut Object) -> *mut Object, Imp>(
                observed_init_with_contents_of_url,
            ),
        );
        replace_lock_new();
        replace_method(
            class!(NSLock),
            sel!(lock),
            &LOCK,
            std::mem::transmute::<extern "C" fn(*mut Object, Sel), Imp>(observed_lock),
        );
        replace_method(
            class!(NSLock),
            sel!(unlock),
            &UNLOCK,
            std::mem::transmute::<extern "C" fn(*mut Object, Sel), Imp>(observed_unlock),
        );
    }
}

extern "C" fn observed_default_center(class: &Class, selector: Sel) -> *mut Object {
    let original: extern "C" fn(&Class, Sel) -> *mut Object =
        unsafe { std::mem::transmute(DEFAULT_CENTER.load(Ordering::SeqCst)) };
    if in_native_call() {
        return original(class, selector);
    }
    let role = role();
    send(Event::CenterEntered(role));
    if scenario() == STALE_AFTER_GENERATION_CHECK && role == Role::StaleArtwork {
        wait_at_gate(STALE_CENTER_GATE);
    }
    let _native = NativeCall::enter();
    original(class, selector)
}

extern "C" fn observed_now_playing_info(object: *mut Object, selector: Sel) -> *mut Object {
    let original: extern "C" fn(*mut Object, Sel) -> *mut Object =
        unsafe { std::mem::transmute(NOW_PLAYING_INFO.load(Ordering::SeqCst)) };
    if in_native_call() {
        return original(object, selector);
    }
    let info = {
        let _native = NativeCall::enter();
        original(object, selector)
    };
    let role = role();
    let gate = match (scenario(), role) {
        (ARTWORK_THEN_PROGRESS, Role::Artwork) => Some(ARTWORK_READ_GATE),
        (PROGRESS_THEN_ARTWORK, Role::Progress) => Some(PROGRESS_READ_GATE),
        _ => None,
    };
    if gate.is_some() {
        assert!(!info.is_null(), "the controlled snapshot must not be nil");
        unsafe {
            // The competitor can replace the center's dictionary while this snapshot is gated.
            let _: *mut Object = msg_send![info, retain];
            let _: *mut Object = msg_send![info, autorelease];
        }
    }
    send(Event::SnapshotRead(role));
    if let Some(gate) = gate {
        wait_at_gate(gate);
    }
    info
}

extern "C" fn observed_set_now_playing_info(object: *mut Object, selector: Sel, info: *mut Object) {
    let original: extern "C" fn(*mut Object, Sel, *mut Object) =
        unsafe { std::mem::transmute(SET_NOW_PLAYING_INFO.load(Ordering::SeqCst)) };
    if in_native_call() {
        return original(object, selector, info);
    }
    let role = role();
    send(Event::PublishEntered(role));
    if scenario() == ARTWORK_BEFORE_METADATA && role == Role::Metadata {
        wait_at_gate(METADATA_GATE);
    }
    {
        let _native = NativeCall::enter();
        original(object, selector, info);
    }
    send(Event::Published(role));
}

extern "C" fn observed_init_with_contents_of_url(
    object: *mut Object,
    selector: Sel,
    url: *mut Object,
) -> *mut Object {
    let original: extern "C" fn(*mut Object, Sel, *mut Object) -> *mut Object =
        unsafe { std::mem::transmute(INIT_WITH_CONTENTS_OF_URL.load(Ordering::SeqCst)) };
    if in_native_call() {
        return original(object, selector, url);
    }
    let artwork_role = match scenario() {
        STALE_AFTER_GENERATION_CHECK => {
            if IMAGE_COUNT.fetch_add(1, Ordering::SeqCst) == 0 {
                Role::StaleArtwork
            } else {
                Role::FreshArtwork
            }
        }
        _ => Role::Artwork,
    };
    ROLE.with(|role| role.set(artwork_role));
    send(Event::ImageEntered(artwork_role));
    match scenario() {
        ARTWORK_THEN_PROGRESS | PROGRESS_THEN_ARTWORK => wait_at_gate(IMAGE_GATE),
        _ => {}
    }
    let image = {
        let _native = NativeCall::enter();
        original(object, selector, url)
    };
    send(Event::ImageLoaded(artwork_role));
    image
}

extern "C" fn observed_new_lock(class: &Class, selector: Sel) -> *mut Object {
    let original: extern "C" fn(&Class, Sel) -> *mut Object =
        unsafe { std::mem::transmute(NEW_LOCK.load(Ordering::SeqCst)) };
    if in_native_call() {
        return original(class, selector);
    }
    let lock = {
        let _native = NativeCall::enter();
        original(class, selector)
    };
    if in_publication_call() && !lock.is_null() {
        let _ = BACKEND_LOCK.compare_exchange(0, lock as usize, Ordering::SeqCst, Ordering::SeqCst);
    }
    lock
}

fn is_backend_lock(object: *mut Object) -> bool {
    let backend = BACKEND_LOCK.load(Ordering::SeqCst);
    backend != 0 && object as usize == backend
}

extern "C" fn observed_lock(object: *mut Object, selector: Sel) {
    let original: extern "C" fn(*mut Object, Sel) =
        unsafe { std::mem::transmute(LOCK.load(Ordering::SeqCst)) };
    if in_native_call() || !is_backend_lock(object) {
        return original(object, selector);
    }
    send(Event::LockAttempt(role()));
    let _native = NativeCall::enter();
    original(object, selector)
}

extern "C" fn observed_unlock(object: *mut Object, selector: Sel) {
    let original: extern "C" fn(*mut Object, Sel) =
        unsafe { std::mem::transmute(UNLOCK.load(Ordering::SeqCst)) };
    if in_native_call() || !is_backend_lock(object) {
        return original(object, selector);
    }
    {
        let _native = NativeCall::enter();
        original(object, selector);
    }
    send(Event::Unlocked(role()));
}

#[link(name = "MediaPlayer", kind = "framework")]
unsafe extern "C" {
    static MPMediaItemPropertyTitle: *mut Object;
    static MPMediaItemPropertyArtwork: *mut Object;
    static MPNowPlayingInfoPropertyElapsedPlaybackTime: *mut Object;
}

#[derive(Debug)]
struct Snapshot {
    title: Option<String>,
    artwork: usize,
    progress: Option<f64>,
}

fn snapshot() -> Snapshot {
    autoreleasepool(|| unsafe {
        let center: *mut Object = msg_send![class!(MPNowPlayingInfoCenter), defaultCenter];
        let info: *mut Object = msg_send![center, nowPlayingInfo];
        let title: *mut Object = msg_send![info, objectForKey: MPMediaItemPropertyTitle];
        let title = if title.is_null() {
            None
        } else {
            let title: *const c_char = msg_send![title, UTF8String];
            Some(CStr::from_ptr(title).to_string_lossy().into_owned())
        };
        let artwork: *mut Object = msg_send![info, objectForKey: MPMediaItemPropertyArtwork];
        let progress: *mut Object = msg_send![
            info,
            objectForKey: MPNowPlayingInfoPropertyElapsedPlaybackTime
        ];
        let progress = if progress.is_null() {
            None
        } else {
            Some(msg_send![progress, doubleValue])
        };
        Snapshot {
            title,
            artwork: artwork as usize,
            progress,
        }
    })
}

fn clear_now_playing() {
    autoreleasepool(|| unsafe {
        let center: *mut Object = msg_send![class!(MPNowPlayingInfoCenter), defaultCenter];
        let _: () = msg_send![center, setNowPlayingInfo: std::ptr::null_mut::<Object>()];
    });
}

fn assert_snapshot(title: &str, artwork: Option<usize>, progress: f64) {
    let snapshot = snapshot();
    assert_eq!(snapshot.title.as_deref(), Some(title));
    match artwork {
        Some(0) => assert_ne!(snapshot.artwork, 0, "missing artwork: {:?}", snapshot),
        Some(expected) => assert_eq!(snapshot.artwork, expected, "wrong artwork"),
        None => assert_eq!(snapshot.artwork, 0, "unexpected artwork"),
    }
    assert_eq!(snapshot.progress, Some(progress), "wrong latest progress");
}

struct Cover {
    path: PathBuf,
    url: String,
}

impl Cover {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "souvlaki-ordering-{}-{}.png",
            std::process::id(),
            name
        ));
        fs::write(&path, PNG).unwrap();
        let url = format!("file://{}", path.display());
        Self { path, url }
    }
}

impl Drop for Cover {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn controls() -> MediaControls {
    MediaControls::new(PlatformConfig {
        dbus_name: "souvlaki_test",
        display_name: "Souvlaki test",
        hwnd: None,
    })
    .unwrap()
}

fn set_metadata(role: Role, title: &str, cover_url: Option<&str>) {
    with_role(role, || {
        let mut controls = controls();
        with_publication_call(|| {
            controls.set_metadata(MediaMetadata {
                title: Some(title),
                artist: Some("Ordering test artist"),
                album: Some("Ordering test album"),
                cover_url,
                duration: Some(Duration::from_secs(200)),
            })
        })
        .unwrap();
    });
}

fn spawn_metadata(role: Role, title: &'static str, cover_url: String) -> JoinHandle<()> {
    thread::spawn(move || set_metadata(role, title, Some(&cover_url)))
}

fn set_progress(role: Role, seconds: u64) {
    with_role(role, || {
        let mut controls = controls();
        with_publication_call(|| {
            controls.set_playback(MediaPlayback::Paused {
                progress: Some(MediaPosition(Duration::from_secs(seconds))),
            })
        })
        .unwrap();
    });
}

fn spawn_progress(seconds: u64) -> JoinHandle<()> {
    thread::spawn(move || set_progress(Role::Progress, seconds))
}

fn published_or_locked(events: &mut Events, role: Role) -> Event {
    events.wait(|event| *event == Event::Published(role) || *event == Event::LockAttempt(role))
}

#[test]
fn artwork_completing_before_metadata_is_not_erased() {
    let _serial = TEST_SERIALIZER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let cover = Cover::new("before-metadata");
    let mut events = start(ARTWORK_BEFORE_METADATA);
    set_metadata(Role::None, "Initial metadata", None);
    let metadata = spawn_metadata(Role::Metadata, "Artwork before metadata", cover.url.clone());
    events.wait(|event| *event == Event::PublishEntered(Role::Metadata));
    events.wait(|event| *event == Event::ImageLoaded(Role::Artwork));
    let artwork = published_or_locked(&mut events, Role::Artwork);

    let progress = spawn_progress(25);
    published_or_locked(&mut events, Role::Progress);
    open_gate(METADATA_GATE);
    metadata.join().unwrap();
    progress.join().unwrap();
    if artwork == Event::LockAttempt(Role::Artwork) {
        events.wait(|event| *event == Event::Published(Role::Artwork));
    }

    assert_snapshot("Artwork before metadata", Some(0), 25.0);
    finish();
}

#[test]
fn artwork_cannot_replace_a_newer_progress_snapshot() {
    let _serial = TEST_SERIALIZER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let cover = Cover::new("artwork-progress");
    let mut events = start(ARTWORK_THEN_PROGRESS);
    set_metadata(
        Role::Metadata,
        "Artwork then progress",
        Some(cover.url.as_str()),
    );
    events.wait(|event| *event == Event::ImageEntered(Role::Artwork));
    set_progress(Role::None, 10);
    open_gate(IMAGE_GATE);
    events.wait(|event| *event == Event::SnapshotRead(Role::Artwork));

    let progress = spawn_progress(26);
    published_or_locked(&mut events, Role::Progress);
    open_gate(ARTWORK_READ_GATE);
    progress.join().unwrap();
    events.wait(|event| *event == Event::Published(Role::Artwork));

    assert_snapshot("Artwork then progress", Some(0), 26.0);
    finish();
}

#[test]
fn progress_cannot_replace_a_newer_artwork_snapshot() {
    let _serial = TEST_SERIALIZER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let cover = Cover::new("progress-artwork");
    let mut events = start(PROGRESS_THEN_ARTWORK);
    set_metadata(
        Role::Metadata,
        "Progress then artwork",
        Some(cover.url.as_str()),
    );
    events.wait(|event| *event == Event::ImageEntered(Role::Artwork));

    let progress = spawn_progress(27);
    events.wait(|event| *event == Event::SnapshotRead(Role::Progress));
    open_gate(IMAGE_GATE);
    let artwork = published_or_locked(&mut events, Role::Artwork);
    open_gate(PROGRESS_READ_GATE);
    progress.join().unwrap();
    if artwork == Event::LockAttempt(Role::Artwork) {
        events.wait(|event| *event == Event::Published(Role::Artwork));
    }

    assert_snapshot("Progress then artwork", Some(0), 27.0);
    finish();
}

#[test]
fn stale_artwork_cannot_publish_after_its_generation_check() {
    let _serial = TEST_SERIALIZER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let stale_cover = Cover::new("stale");
    let fresh_cover = Cover::new("fresh");
    let mut events = start(STALE_AFTER_GENERATION_CHECK);
    set_metadata(Role::Metadata, "Old track", Some(stale_cover.url.as_str()));
    events.wait(|event| *event == Event::CenterEntered(Role::StaleArtwork));

    set_metadata(Role::Metadata, "New track", Some(fresh_cover.url.as_str()));
    events.wait(|event| *event == Event::Published(Role::FreshArtwork));
    set_progress(Role::None, 28);
    let fresh_artwork = snapshot().artwork;
    assert_ne!(fresh_artwork, 0, "the new track has no artwork");
    open_gate(STALE_CENTER_GATE);
    events.wait(|event| {
        *event == Event::Published(Role::StaleArtwork)
            || *event == Event::Unlocked(Role::StaleArtwork)
    });

    assert_snapshot("New track", Some(fresh_artwork), 28.0);
    finish();
}

#[test]
fn metadata_preserves_progress_for_the_same_track() {
    let _serial = TEST_SERIALIZER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _events = start(METADATA_AFTER_PROGRESS);
    set_metadata(Role::Metadata, "Same track", None);
    set_progress(Role::None, 29);
    set_metadata(Role::Metadata, "Same track", None);

    assert_snapshot("Same track", None, 29.0);
    finish();
}
