//! Reads raw finger positions from built-in and Magic trackpads (MultitouchSupport,
//! loaded at run time) and feeds them to the gesture recognizer.

use crate::engine::engine;
use crate::gestures::{Recognizer, Touch};
use std::collections::HashMap;
use std::ffi::{c_void, CString};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[repr(C)]
#[derive(Clone, Copy)]
struct MtPoint {
    x: f32,
    y: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MtReadout {
    pos: MtPoint,
    vel: MtPoint,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MtTouch {
    frame: i32,
    timestamp: f64,
    identifier: i32,
    state: i32,
    finger_id: i32,
    hand_id: i32,
    normalized: MtReadout,
    size: f32,
    zero1: i32,
    angle: f32,
    major_axis: f32,
    minor_axis: f32,
    mm: MtReadout,
    zero2: [i32; 2],
    unk2: f32,
}

// MultitouchSupport hands over touches 0x60 bytes apart, with the normalised position at
// offset 0x20; these checks keep the struct in step with that layout.
const _: () = assert!(std::mem::size_of::<MtTouch>() == 0x60);
const _: () = assert!(std::mem::offset_of!(MtTouch, normalized) == 0x20);

type Callback = extern "C" fn(*mut c_void, *const MtTouch, i32, f64, i32) -> i32;
type CreateList = unsafe extern "C" fn() -> *const c_void;
type Register = unsafe extern "C" fn(*const c_void, Callback);
type StartDev = unsafe extern "C" fn(*const c_void, i32) -> i32;
type StopDev = unsafe extern "C" fn(*const c_void) -> i32;
type FamilyId = unsafe extern "C" fn(*const c_void, *mut i32) -> i32;

static RECOGNIZERS: Mutex<Option<HashMap<usize, Recognizer>>> = Mutex::new(None);
static LAST_DEVICE: Mutex<usize> = Mutex::new(0);

/// The touch going on now was used for a click: don't also report it as a tap.
pub fn consume_current() {
    let dev = *LAST_DEVICE.lock().unwrap();
    if let Some(map) = RECOGNIZERS.lock().unwrap().as_mut() {
        if let Some(r) = map.get_mut(&dev) {
            r.mark_consumed();
        }
    }
}

extern "C" fn on_frame(device: *mut c_void, touches: *const MtTouch, n: i32, ts: f64, _frame: i32) -> i32 {
    let _ = std::panic::catch_unwind(|| {
        let list: &[MtTouch] = if touches.is_null() || n <= 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(touches, n as usize) }
        };
        // 3 = finger landing, 4 = touching.
        let down: Vec<Touch> = list
            .iter()
            .filter(|t| t.state == 3 || t.state == 4)
            .map(|t| Touch { id: t.identifier, x: t.normalized.pos.x, y: t.normalized.pos.y })
            .collect();
        let eng = engine();
        eng.finger_count.store(down.len(), Ordering::SeqCst);
        if let Ok(mut v) = eng.touches.lock() {
            *v = down.iter().map(|t| (t.x, t.y)).collect();
        }
        *LAST_DEVICE.lock().unwrap() = device as usize;
        let gestures = {
            let mut g = RECOGNIZERS.lock().unwrap();
            let map = g.get_or_insert_with(HashMap::new);
            map.entry(device as usize).or_default().feed(&down, ts)
        };
        for g in gestures {
            eng.gesture(g);
        }
        if eng.ctx.get().is_some() {
            eng.repaint();
        }
    });
    0
}

/// The device list currently registered (a retained CFArray, kept as an address), 0 if none.
static DEVICES: Mutex<usize> = Mutex::new(0);

struct Api {
    create: CreateList,
    register: Register,
    unregister: Option<Register>,
    startd: StartDev,
    stopd: Option<StopDev>,
    family: Option<FamilyId>,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let path = CString::new("/System/Library/PrivateFrameworks/MultitouchSupport.framework/MultitouchSupport").unwrap();
        let lib = libc::dlopen(path.as_ptr(), libc::RTLD_NOW);
        if lib.is_null() {
            return None;
        }
        let sym = |name: &str| {
            let c = CString::new(name).unwrap();
            let p = libc::dlsym(lib, c.as_ptr());
            if p.is_null() { None } else { Some(p) }
        };
        Some(Api {
            create: std::mem::transmute::<*mut c_void, CreateList>(sym("MTDeviceCreateList")?),
            register: std::mem::transmute::<*mut c_void, Register>(sym("MTRegisterContactFrameCallback")?),
            unregister: sym("MTUnregisterContactFrameCallback").map(|p| std::mem::transmute::<*mut c_void, Register>(p)),
            startd: std::mem::transmute::<*mut c_void, StartDev>(sym("MTDeviceStart")?),
            stopd: sym("MTDeviceStop").map(|p| std::mem::transmute::<*mut c_void, StopDev>(p)),
            family: sym("MTDeviceGetFamilyID").map(|p| std::mem::transmute::<*mut c_void, FamilyId>(p)),
        })
    })
    .as_ref()
}

/// Register the frame callback on every trackpad, replacing any devices registered before.
/// macOS recreates the multitouch devices when the Mac wakes up (and when a trackpad is
/// connected), and the old ones stop sending frames, so this runs again after every wake.
fn register_devices() {
    let Some(api) = api() else { return };
    let mut current = DEVICES.lock().unwrap();
    unsafe {
        if *current != 0 {
            let old = *current as *const c_void;
            for i in 0..super::ffi::CFArrayGetCount(old) {
                let dev = super::ffi::CFArrayGetValueAtIndex(old, i);
                if let Some(un) = api.unregister {
                    un(dev, on_frame);
                }
                if let Some(stop) = api.stopd {
                    stop(dev);
                }
            }
            super::ffi::CFRelease(old);
            *current = 0;
        }
        // Touches in flight belonged to the old devices.
        if let Some(map) = RECOGNIZERS.lock().unwrap().as_mut() {
            map.clear();
        }
        engine().finger_count.store(0, Ordering::SeqCst);

        let list = (api.create)();
        if list.is_null() {
            engine().trackpads.store(0, Ordering::SeqCst);
            return;
        }
        let mut pads = 0;
        for i in 0..super::ffi::CFArrayGetCount(list) {
            let dev = super::ffi::CFArrayGetValueAtIndex(list, i);
            if let Some(f) = api.family {
                let mut id = 0;
                f(dev, &mut id);
                // 112 and 113 are Magic Mice: their surface is not a trackpad.
                if id == 112 || id == 113 {
                    continue;
                }
            }
            (api.register)(dev, on_frame);
            (api.startd)(dev, 0);
            pads += 1;
        }
        *current = list as usize;
        engine().trackpads.store(pads, Ordering::SeqCst);
    }
}

/// How often the watcher checks for a wake or a change in the number of trackpads.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// Wall-clock time beyond the monotonic time that means the Mac slept in between.
const SLEEP_GAP: Duration = Duration::from_secs(3);
/// Wait after a wake before registering again, so the devices are ready.
const WAKE_SETTLE: Duration = Duration::from_secs(1);

/// Number of multitouch devices macOS reports right now (trackpads and Magic Mice).
fn device_count() -> isize {
    let Some(api) = api() else { return 0 };
    unsafe {
        let list = (api.create)();
        if list.is_null() {
            return 0;
        }
        let n = super::ffi::CFArrayGetCount(list);
        super::ffi::CFRelease(list);
        n
    }
}

fn registered_count() -> isize {
    let current = *DEVICES.lock().unwrap();
    if current == 0 { 0 } else { unsafe { super::ffi::CFArrayGetCount(current as *const c_void) } }
}

pub fn start() {
    register_devices();
    // Instant (mach_absolute_time) stops while the Mac sleeps and the wall clock doesn't, so a
    // gap between them means it woke up: register the new devices.
    std::thread::Builder::new()
        .name("multitouch-watch".into())
        .spawn(|| {
            let mut mono = Instant::now();
            let mut wall = SystemTime::now();
            let mut ticks = 0u32;
            loop {
                std::thread::sleep(WATCH_INTERVAL);
                let (m, w) = (Instant::now(), SystemTime::now());
                let slept = w.duration_since(wall).unwrap_or_default().saturating_sub(m - mono) > SLEEP_GAP;
                ticks = ticks.wrapping_add(1);
                if slept {
                    std::thread::sleep(WAKE_SETTLE);
                    super::log::write("multitouch: woke up, registering the trackpads again");
                    register_devices();
                } else if ticks % 5 == 0 && device_count() != registered_count() {
                    super::log::write("multitouch: trackpads changed, registering again");
                    register_devices();
                }
                mono = Instant::now();
                wall = SystemTime::now();
            }
        })
        .ok();
}
