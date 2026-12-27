use anyhow::{anyhow, Context, Result};
use evdev::raw_stream::RawDevice;
use evdev::{AbsoluteAxisCode, EventSummary, InputEvent, KeyCode, PropType, SynchronizationCode};
use skyward_config::{Touch as TouchConfig, Transform, Write};
use skyward_sys::sleep::Wakeful;
use skyward_ui::app::{Key, Touch};
use skyward_ui::slots::Slots;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Event {
    /// A touch, when the panel reported it on [`monotonic_ms`]'s clock, and
    /// the screen it landed on: 0 the phone's own, 1 the cover of a phone
    /// that folds.
    Touch(Touch, u64, usize),
    /// A button going down, or coming back up.
    Key(Key, bool),
    /// The touch controller recognized a wake gesture.
    Wake,
}

/// Milliseconds on the monotonic clock, which the touch panel stamps its
/// events with.
pub fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    assert_eq!(rc, 0, "read the monotonic clock");
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

const KEYS: [KeyCode; 5] = [KeyCode::KEY_POWER, KeyCode::KEY_VOLUMEUP, KeyCode::KEY_VOLUMEDOWN, KeyCode::KEY_BACK, KeyCode::KEY_WAKEUP];

fn key_of(code: KeyCode) -> Option<Key> {
    match code {
        KeyCode::KEY_POWER => Some(Key::Power),
        KeyCode::KEY_VOLUMEUP => Some(Key::VolumeUp),
        KeyCode::KEY_VOLUMEDOWN => Some(Key::VolumeDown),
        KeyCode::KEY_BACK => Some(Key::Back),
        _ => None,
    }
}

/// A device read failed because it was unplugged.
fn gone(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENODEV)
}

/// Each slot's value of a multitouch axis. The kernel keeps multitouch
/// values per slot, apart from the axis state the ABS queries return, and
/// hands them out through EVIOCGMTSLOTS: the axis code, then one value per
/// slot.
fn slot_values(dev: &RawDevice, axis: AbsoluteAxisCode, slots: usize) -> io::Result<Vec<i32>> {
    let mut buf = vec![0i32; 1 + slots];
    buf[0] = i32::from(axis.0);
    // _IOC(_IOC_READ, 'E', 0x0a, size)
    let request = (2u32 << 30) | (((buf.len() * 4) as u32) << 16) | (u32::from(b'E') << 8) | 0x0a;
    if unsafe { libc::ioctl(dev.as_raw_fd(), request as _, buf.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf.split_off(1))
}

/// Where a raw panel point lands on the page, after the turn the panel is
/// held at: the ranges are the panel's own, and `transform` says how its
/// coordinates are turned to the page's.
fn placed(raw: (i32, i32), x_range: (i32, i32), y_range: (i32, i32), transform: Transform, w: f32, h: f32) -> (f32, f32) {
    let span = |r: (i32, i32)| (r.1 - r.0).max(1) as f32;
    let u = ((raw.0 - x_range.0) as f32 / span(x_range)).clamp(0.0, 1.0);
    let v = ((raw.1 - y_range.0) as f32 / span(y_range)).clamp(0.0, 1.0);
    match transform {
        Transform::None => (u * w, v * h),
        Transform::Rotate90Cw => ((1.0 - v) * w, u * h),
        Transform::Rotate90Ccw => (v * w, (1.0 - u) * h),
        Transform::Rotate180 => ((1.0 - u) * w, (1.0 - v) * h),
    }
}

/// The direct-touch panel: every finger it follows, each in a slot of its
/// own (multitouch protocol B).
struct Panel {
    dev: RawDevice,
    path: PathBuf,
    x_range: (i32, i32),
    y_range: (i32, i32),
    slots: Slots,
    transform: Transform,
    /// The screen this panel's touches land on, in pixels, as the pages are
    /// laid out for it.
    w: f32,
    h: f32,
    /// The cover's digitizer reports in the frame memory's own orientation,
    /// which is the pages' turned half a turn.
    flip: bool,
    /// The kernel dropped events that were not read in time; what arrives
    /// up to the next report is incomplete.
    dropped: bool,
}

impl Panel {
    fn new(path: PathBuf, dev: RawDevice, transform: Transform, w: f32, h: f32, flip: bool) -> Result<Self> {
        let mut x_range = None;
        let mut y_range = None;
        let mut slots = 1;
        for (axis, info) in dev.get_absinfo().context("read touch axis ranges")? {
            match axis {
                AbsoluteAxisCode::ABS_MT_POSITION_X => x_range = Some((info.minimum(), info.maximum())),
                AbsoluteAxisCode::ABS_MT_POSITION_Y => y_range = Some((info.minimum(), info.maximum())),
                AbsoluteAxisCode::ABS_MT_SLOT => slots = info.maximum() as usize + 1,
                _ => {}
            }
        }
        let x_range = x_range.ok_or_else(|| anyhow!("touch panel reports no X range"))?;
        let y_range = y_range.ok_or_else(|| anyhow!("touch panel reports no Y range"))?;
        // Stamp events with the clock the UI keeps time by: how fast a
        // finger moved when it lifted is measured from these stamps.
        // EVIOCSCLOCKID: _IOW('E', 0xa0, int)
        let request = (1u32 << 30) | (4u32 << 16) | (u32::from(b'E') << 8) | 0xa0;
        let clock: libc::c_int = libc::CLOCK_MONOTONIC;
        if unsafe { libc::ioctl(dev.as_raw_fd(), request as _, &clock) } < 0 {
            return Err(io::Error::last_os_error()).context("stamp touch events with the monotonic clock");
        }
        set_nonblocking(dev.as_raw_fd()).context("make touch non-blocking")?;
        let mut panel = Panel {
            dev,
            path,
            x_range,
            y_range,
            slots: Slots::new(slots),
            transform,
            w,
            h,
            flip,
            dropped: false,
        };
        // The kernel drops a position equal to the one a slot already holds,
        // so a touch landing where the last one lifted carries no position;
        // start from what the panel holds now.
        panel.resync().context("read the touch state")?;
        eprintln!("touch {:?}: x {:?} y {:?}, {slots} slots, slot 0 at {:?}", panel.dev.name().unwrap_or("?"), x_range, y_range, panel.slots.at(0));
        Ok(panel)
    }

    /// Read the current slot and every slot's finger back from the panel.
    fn resync(&mut self) -> io::Result<()> {
        let count = self.slots.count();
        let current = self.dev.get_abs_state()?[usize::from(AbsoluteAxisCode::ABS_MT_SLOT.0)].value as usize;
        let contacts = slot_values(&self.dev, AbsoluteAxisCode::ABS_MT_TRACKING_ID, count)?;
        let xs = slot_values(&self.dev, AbsoluteAxisCode::ABS_MT_POSITION_X, count)?;
        let ys = slot_values(&self.dev, AbsoluteAxisCode::ABS_MT_POSITION_Y, count)?;
        self.slots.restore(current, &contacts, &xs, &ys);
        Ok(())
    }

    fn read(&mut self, which: usize, out: &mut Vec<Event>) -> io::Result<()> {
        let (w, h) = (self.w, self.h);
        let events: Vec<InputEvent> = match self.dev.fetch_events() {
            Ok(events) => events.collect(),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        };
        for e in events {
            match e.destructure() {
                // Skip to the next report and read the state back there.
                EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _) => self.dropped = true,
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                    if std::mem::take(&mut self.dropped) {
                        self.resync()?;
                    }
                    let time = e.as_ref().time;
                    let at = time.tv_sec as u64 * 1000 + time.tv_usec as u64 / 1000;
                    let (x_range, y_range) = (self.x_range, self.y_range);
                    let (transform, flip) = (self.transform, self.flip);
                    let place = move |x: i32, y: i32| {
                        let (x, y) = placed((x, y), x_range, y_range, transform, w, h);
                        if flip { (w - x, h - y) } else { (x, y) }
                    };
                    out.extend(self.slots.report(place).into_iter().map(|touch| Event::Touch(touch, at, which)));
                }
                _ if self.dropped => {}
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_SLOT, v) => self.slots.select(v as usize),
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_TRACKING_ID, v) => self.slots.contact(v),
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_X, v) => self.slots.x(v),
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_Y, v) => self.slots.y(v),
                _ => {}
            }
        }
        Ok(())
    }
}

/// What a switch holds now, trimmed, when it can be read back at all.
fn held_value(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Write the touchscreen's settings and check that the controller keeps them:
/// what is written can be let go again by a controller whose driver is still
/// coming back up, so a setting that does not read back as written is written
/// once more. `what` names this moment in the log, for the one case that does
/// not end as told.
fn arm(writes: &[Write], what: &str) -> Result<()> {
    for w in writes {
        let want = w.value.trim();
        let mut took = false;
        for attempt in 0..3u32 {
            fs::write(&w.path, &w.value).with_context(|| format!("write {} to {}", w.value, w.path))?;
            match held_value(&w.path) {
                // A switch that cannot be read back is taken to be written.
                None => {
                    took = true;
                    break;
                }
                Some(held) if held == want => {
                    took = true;
                    break;
                }
                Some(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(20)),
                Some(_) => {}
            }
        }
        if !took {
            let held = held_value(&w.path).unwrap_or_default();
            skyward_sys::kmsg(&format!("the touchscreen {what} let {} go, holding {held} at {}", w.value, w.path))?;
        }
    }
    Ok(())
}

fn schedule_rearm(writes: &[Write]) {
    if writes.is_empty() {
        return;
    }
    let writes = writes.to_vec();
    std::thread::spawn(move || {
        for after in [Duration::from_millis(250), Duration::from_millis(750)] {
            std::thread::sleep(after);
            if let Err(e) = arm(&writes, "once more") {
                eprintln!("touch settings not written again: {e:#}");
            }
        }
    });
}

// A replacement can inherit a rejected panel's event number before the old fd reports ENODEV.
#[derive(Default)]
struct SeenInputs(HashMap<PathBuf, bool>);

impl SeenInputs {
    fn first_visit(&mut self, path: &Path, matches_panel: bool) -> bool {
        if self.0.get(path) == Some(&matches_panel) {
            return false;
        }
        self.0.insert(path.to_owned(), matches_panel);
        true
    }

    fn forget(&mut self, path: &Path, matches_panel: bool) {
        if self.0.get(path) == Some(&matches_panel) {
            self.0.remove(path);
        }
    }
}

#[derive(Clone, Copy)]
enum Scan {
    Discover,
    Wake,
}

impl Scan {
    fn retry_named_attach(self, named: bool) -> bool {
        named && matches!(self, Self::Discover)
    }
}

/// The touchscreen and the hardware buttons. /dev/input is watched, so a
/// device that shows up later, such as a touch panel whose driver module
/// loads after the UI starts, is picked up when it appears.
pub struct Inputs {
    watch: OwnedFd,
    /// The watch and every device taken in: a touch or a key press keeps
    /// the phone awake until it is read.
    wakeful: Wakeful,
    panel: Option<Panel>,
    /// The cover panel's touchscreen, on a phone that folds.
    cover: Option<Panel>,
    buttons: Vec<(PathBuf, RawDevice)>,
    seen: SeenInputs,
    touch: TouchConfig,
    w: f32,
    h: f32,
    /// The cover screen's own size, for touches landing on it.
    cw: f32,
    ch: f32,
}

impl Inputs {
    pub fn open(w: u32, h: u32, touch: TouchConfig) -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("create inotify instance");
        }
        let watch = unsafe { OwnedFd::from_raw_fd(fd) };
        let dir = CString::new("/dev/input")?;
        // IN_ATTRIB too: ueventd sets a node's owner and mode right after
        // creating it, and the node may only open once that is done.
        if unsafe { libc::inotify_add_watch(fd, dir.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) } < 0 {
            return Err(io::Error::last_os_error()).context("watch /dev/input");
        }
        let wakeful = Wakeful::new()?;
        wakeful.add(fd)?;
        let mut inputs = Inputs {
            watch,
            wakeful,
            panel: None,
            cover: None,
            buttons: Vec::new(),
            seen: SeenInputs::default(),
            touch,
            w: w as f32,
            h: h as f32,
            cw: 0.0,
            ch: 0.0,
        };
        inputs.scan(Scan::Discover)?;
        if inputs.panel.is_none() {
            eprintln!("no touch panel yet; waiting for one to appear under /dev/input");
        }
        Ok(inputs)
    }

    fn take_panel(&mut self, path: PathBuf, dev: RawDevice) -> Result<()> {
        self.wakeful.add(dev.as_raw_fd())?;
        self.panel = Some(Panel::new(path, dev, self.touch.transform, self.w, self.h, false)?);
        arm(&self.touch.writes, "as it came up")?;
        for w in &self.touch.writes {
            skyward_sys::kmsg(&format!("wrote {} to {} for the touchscreen", w.value, w.path))?;
        }
        Ok(())
    }

    /// Take in the devices under /dev/input not seen before: the first
    /// matching direct multitouch device as the panel, and every device with a
    /// power, volume or back key as buttons. A panel taken in is told what
    /// the device description writes to the touchscreen.
    fn scan(&mut self, reason: Scan) -> Result<()> {
        // A device named in the configuration is taken first, whether or not
        // it says it is a direct multitouch panel: a userspace remapper's
        // virtual device need not.
        if self.panel.is_none()
            && let Some(path) = self.touch.remapped_device.as_deref().map(PathBuf::from)
            && path.exists()
        {
            match RawDevice::open(&path) {
                Ok(dev) => {
                    eprintln!("using the configured touch device {}", path.display());
                    let matches_panel = self.touch.matches_panel(dev.name());
                    self.take_panel(path.clone(), dev)?;
                    self.seen.first_visit(&path, matches_panel);
                }
                Err(e) => {
                    eprintln!("the configured touch device {} did not open: {e}", path.display());
                }
            }
        }
        for (path, dev) in evdev::raw_stream::enumerate() {
            let matches_panel = self.touch.matches_panel(dev.name());
            if !self.seen.first_visit(&path, matches_panel) {
                continue;
            }
            let direct = dev.properties().contains(PropType::DIRECT);
            let mt = dev
                .supported_absolute_axes()
                .is_some_and(|a| a.contains(AbsoluteAxisCode::ABS_MT_POSITION_X) && a.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y));
            let keys = dev.supported_keys().is_some_and(|k| KEYS.iter().any(|c| k.contains(*c)));
            eprintln!("input {}: {:?} direct={direct} multitouch={mt} keys={keys}", path.display(), dev.name().unwrap_or("?"));
            if direct && mt && self.panel.is_none() && matches_panel {
                self.take_panel(path, dev)?;
                // Goodix can echo a cached setting before its hardware callback is registered.
                if reason.retry_named_attach(self.touch.name.is_some()) {
                    schedule_rearm(&self.touch.writes);
                }
            } else if mt && self.cover.is_none() && self.cw > 0.0 {
                // The cover screen's digitizer has no DIRECT property; it is
                // taken for the panel the pages are laid out for at the
                // cover's own size.
                match Panel::new(path, dev, Transform::None, self.cw, self.ch, true) {
                    Ok(panel) => {
                        self.wakeful.add(panel.dev.as_raw_fd())?;
                        self.cover = Some(panel);
                    }
                    Err(e) => eprintln!("the cover touchscreen was not taken: {e:#}"),
                }
            } else if keys {
                set_nonblocking(dev.as_raw_fd()).context("make buttons non-blocking")?;
                self.wakeful.add(dev.as_raw_fd())?;
                self.buttons.push((path, dev));
            }
        }
        Ok(())
    }

    /// Empty the watch's queue; true when /dev/input changed.
    fn changed(&self) -> Result<bool> {
        let mut buf = [0u8; 4096];
        let mut any = false;
        loop {
            let n = unsafe { libc::read(self.watch.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                any = true;
                continue;
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                ErrorKind::WouldBlock => return Ok(any),
                ErrorKind::Interrupted => continue,
                _ => return Err(err).context("read /dev/input changes"),
            }
        }
    }

    /// Whether a touch panel has come up.
    pub fn has_panel(&self) -> bool {
        self.panel.is_some() || self.cover.is_some()
    }

    /// The cover screen's size, so touches landing on it are mapped to it;
    /// zero while the cover is not the screen shown.
    pub fn cover_size(&mut self, w: u32, h: u32) {
        self.cw = w as f32;
        self.ch = h as f32;
        if let Err(e) = self.scan(Scan::Discover) {
            eprintln!("touch devices not taken: {e:#}");
        }
    }

    /// After sleep the controller can come back at another event path.
    fn drop_missing_panel(&mut self) -> Result<bool> {
        if let Some(panel) = &self.panel
            && !panel.path.exists()
        {
            let path = panel.path.clone();
            skyward_sys::kmsg(&format!("the touchscreen is no longer at {}, looking for it again", path.display()))?;
            self.seen.forget(&path, self.touch.matches_panel(panel.dev.name()));
            self.panel = None;
            return Ok(true);
        }
        Ok(false)
    }

    /// Tell the touchscreen what the phone's configuration says it needs again,
    /// as when it is taken in: a controller woken from rest or from off takes
    /// its settings afresh, and answers nothing until it has them.
    ///
    /// Woken from a phone that slept, the controller's own driver finishes
    /// coming back on a work of its own, and puts its defaults back in place
    /// after the panel is lit: what is written now can be undone a moment
    /// later, leaving a controller that reports nothing. So the settings are
    /// written again a few times after the panel comes on, each time reading
    /// what the controller holds and writing again if it let the setting go.
    pub fn rearm(&mut self) -> Result<()> {
        if self.drop_missing_panel()? {
            self.scan(Scan::Wake)?;
        }
        if self.panel.is_none() {
            return Ok(());
        }
        arm(&self.touch.writes, "again")?;
        skyward_sys::kmsg("told the touchscreen its settings again, woken with the panel")?;
        if self.touch.resume_delay_ms.is_none() {
            schedule_rearm(&self.touch.writes);
        }
        Ok(())
    }

    /// Readable while a device has something queued, or /dev/input changed.
    pub fn fd(&self) -> RawFd {
        self.wakeful.fd()
    }

    /// Everything the devices have queued, as touches and key presses.
    pub fn read(&mut self) -> Result<Vec<Event>> {
        if self.changed()? {
            self.drop_missing_panel()?;
            self.scan(Scan::Discover)?;
        }
        let mut out = Vec::new();
        if let Some(panel) = &mut self.panel {
            match panel.read(0, &mut out) {
                Ok(()) => {}
                Err(e) if gone(&e) => {
                    eprintln!("input {}: removed", panel.path.display());
                    // The fingers it followed lift with it.
                    let at = monotonic_ms();
                    out.extend(panel.slots.lift_all().into_iter().map(|touch| Event::Touch(touch, at, 0)));
                    self.seen.forget(&panel.path, self.touch.matches_panel(panel.dev.name()));
                    self.panel = None;
                }
                Err(e) => return Err(e).context("read touch events"),
            }
        }
        if let Some(cover) = &mut self.cover {
            match cover.read(1, &mut out) {
                Ok(()) => {}
                Err(e) if gone(&e) => {
                    eprintln!("input {}: removed", cover.path.display());
                    // The fingers it followed lift with it.
                    let at = monotonic_ms();
                    out.extend(cover.slots.lift_all().into_iter().map(|touch| Event::Touch(touch, at, 1)));
                    self.seen.forget(&cover.path, self.touch.matches_panel(cover.dev.name()));
                    self.cover = None;
                }
                Err(e) => return Err(e).context("read cover touch events"),
            }
        }
        let mut removed = Vec::new();
        for (i, (path, b)) in self.buttons.iter_mut().enumerate() {
            match b.fetch_events() {
                Ok(events) => {
                    // The kernel's own repeats of a key held are left out;
                    // the UI times its own. A wake reported by the touch
                    // controller is a press with no release of its own.
                    for e in events {
                        if let EventSummary::Key(_, code, value @ (0 | 1)) = e.destructure() {
                            if code == KeyCode::KEY_WAKEUP {
                                if value == 1 {
                                    out.push(Event::Wake);
                                }
                            } else if let Some(k) = key_of(code) {
                                out.push(Event::Key(k, value == 1));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if gone(&e) => {
                    eprintln!("input {}: removed", path.display());
                    removed.push(i);
                }
                Err(e) => return Err(e).context("read button events"),
            }
        }
        for i in removed.into_iter().rev() {
            let (path, dev) = self.buttons.remove(i);
            self.seen.forget(&path, self.touch.matches_panel(dev.name()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_replacement_is_new_even_at_a_rejected_path() {
        let mut seen = SeenInputs::default();
        let path = PathBuf::from("/dev/input/event7");
        assert!(seen.first_visit(&path, false));
        assert!(!seen.first_visit(&path, false));
        assert!(seen.first_visit(&path, true));
        seen.forget(&path, false); // The rejected device's old button fd reports ENODEV.
        assert!(!seen.first_visit(&path, true));
    }

    #[test]
    fn only_a_named_attachment_outside_wake_needs_its_own_retries() {
        assert!(Scan::Discover.retry_named_attach(true));
        assert!(!Scan::Discover.retry_named_attach(false));
        assert!(!Scan::Wake.retry_named_attach(true));
        assert!(!Scan::Wake.retry_named_attach(false));
    }
}
