//! droidvm's launcher: create Android devices, change their settings, start and stop them.
//!
//! The window is drawn by Rune (github.com/anomalyco/rune). Each device runs in its own droidvm process, which keeps
//! running if the launcher is closed; the launcher finds it again through the lock on its folder.

#[cfg(test)]
mod ui_tests;
mod view;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use droidvm_launcher::device::{self, Config, Device, Paths, Status, SystemImage};
use rune::{AppHandle, AppSpec, Chrome, FileDialogOptions, Image, ImageCache, KeyEvent, MenuItem, TextEdit, Tx, Waker};
use rune_kit::SelectState;
use rune_kit::shell::PaneState;

/// The picture's height in the window, in points.
const PICTURE: f32 = 240.0;

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Good,
    Bad,
}

pub struct Note {
    seq: u64,
    tone: Tone,
    title: String,
    detail: String,
}

/// The "New device" dialog.
pub struct Draft {
    open: bool,
    name: TextEdit,
    image: Option<String>,
    picker: SelectState,
    error: Option<String>,
}

pub struct App {
    paths: Arc<Paths>,
    /// False until the first look at the disk, so the window never flashes "no devices".
    loaded: bool,
    images: Vec<SystemImage>,
    devices: Vec<Device>,
    selected: Option<String>,
    /// Started from here, with droidvm not yet holding its lock.
    launching: HashSet<String>,
    installing: HashSet<String>,
    failures: HashMap<String, String>,
    pictures: HashMap<String, Image>,
    draft: Draft,
    deleting: Option<String>,
    erasing: Option<String>,
    renaming: Option<String>,
    rename: TextEdit,
    screen_picker: SelectState,
    note: Option<Note>,
    notes: u64,
    dropping: bool,
    sidebar: PaneState,
    cache: Option<ImageCache>,
    handle: Option<AppHandle<App>>,
    look: Option<Sender<()>>,
}

impl App {
    fn new() -> App {
        App {
            paths: Arc::new(Paths::default()),
            loaded: false,
            images: Vec::new(),
            devices: Vec::new(),
            selected: None,
            launching: HashSet::new(),
            installing: HashSet::new(),
            failures: HashMap::new(),
            pictures: HashMap::new(),
            draft: Draft {
                open: false,
                name: TextEdit::new(""),
                image: None,
                picker: SelectState::default(),
                error: None,
            },
            deleting: None,
            erasing: None,
            renaming: None,
            rename: TextEdit::new(""),
            screen_picker: SelectState::default(),
            note: None,
            notes: 0,
            dropping: false,
            sidebar: PaneState::new(228.0).range(180.0, 340.0),
            cache: None,
            handle: None,
            look: None,
        }
    }

    fn current(&self) -> Option<&Device> {
        self.devices.iter().find(|d| Some(&d.id) == self.selected.as_ref())
    }

    fn device(&self, id: &str) -> Option<&Device> {
        self.devices.iter().find(|d| d.id == id)
    }

    fn status(&self, d: &Device) -> Status {
        if d.status == Status::Off && self.launching.contains(&d.id) { Status::Starting } else { d.status }
    }

    fn image(&self, id: &str) -> Option<&SystemImage> {
        self.images.iter().find(|i| i.id == id)
    }

    /// Takes in a fresh look at the disk.
    fn set_devices(&mut self, devices: Vec<Device>) {
        for d in &devices {
            let before = self.device(&d.id).map(|d| d.status);
            if d.status != Status::Off {
                self.launching.remove(&d.id);
            }
            let booted = matches!(d.status, Status::On(_));
            if booted && !matches!(before, Some(Status::On(_))) {
                self.failures.remove(&d.id);
                // Give the home screen a moment to draw before taking its picture.
                self.take_picture(d.id.clone(), d.serial(), Duration::from_millis(if self.loaded { 2500 } else { 0 }));
            }
        }
        self.devices = devices;
        self.loaded = true;
        if self.current().is_none() {
            self.selected = self.devices.first().map(|d| d.id.clone());
        }
    }

    fn take_picture(&self, id: String, serial: String, after: Duration) {
        let (paths, Some(handle)) = (self.paths.clone(), self.handle.clone()) else { return };
        std::thread::spawn(move || {
            std::thread::sleep(after);
            if let Some(png) = device::capture(&paths, &id, &serial) {
                handle.update(move |s, _| s.set_picture(id, png));
            }
        });
    }

    fn set_picture(&mut self, id: String, png: Vec<u8>) {
        if let Some(cache) = &self.cache {
            self.pictures.insert(id, cache.load_scaled(png, PICTURE, 2.0));
        }
    }

    fn say(&mut self, tone: Tone, title: impl Into<String>, detail: impl Into<String>) {
        self.notes += 1;
        let seq = self.notes;
        self.note = Some(Note { seq, tone, title: title.into(), detail: detail.into() });
        if let Some(handle) = self.handle.clone() {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(if tone == Tone::Good { 4 } else { 10 }));
                handle.update_if(move |s, _| {
                    let mine = s.note.as_ref().is_some_and(|n| n.seq == seq);
                    if mine {
                        s.note = None;
                    }
                    mine
                });
            });
        }
    }

    /// Asks the watcher to look at the disk now rather than at its next tick.
    fn look_now(&self) {
        if let Some(look) = &self.look {
            let _ = look.send(());
        }
    }

    fn start(&mut self, id: &str) {
        let Some(d) = self.device(id) else { return };
        if self.status(d) != Status::Off {
            return;
        }
        let (config, id) = (d.config.clone(), id.to_owned());
        self.failures.remove(&id);
        self.launching.insert(id.clone());
        let (paths, Some(handle)) = (self.paths.clone(), self.handle.clone()) else { return };
        let images = self.images.clone();
        self.look_now();
        std::thread::spawn(move || {
            let failure = match device::start(&paths, &id, &config) {
                Ok(mut child) => match child.wait() {
                    Ok(code) if code.success() && device::ended_well(&paths, &id) => None,
                    _ => Some(device::failure_reason(&paths, &id)),
                },
                Err(why) => Some(why),
            };
            let devices = device::devices(&paths, &images);
            handle.update(move |s, _| {
                s.launching.remove(&id);
                s.set_devices(devices);
                if let Some(why) = failure {
                    s.failures.insert(id, why);
                }
            });
        });
    }

    fn stop(&mut self, id: &str) {
        let Some(d) = self.device(id).cloned() else { return };
        let (paths, look) = (self.paths.clone(), self.look.clone());
        let handle = self.handle.clone();
        std::thread::spawn(move || {
            // The last thing on screen becomes the device's picture while it is off.
            if let Status::On(_) = d.status
                && let Some(png) = device::capture(&paths, &d.id, &d.serial())
                && let Some(handle) = handle
            {
                let id = d.id.clone();
                handle.update(move |s, _| s.set_picture(id, png));
            }
            device::stop(&paths, &d.id);
            if let Some(look) = look {
                let _ = look.send(());
            }
        });
    }

    fn edit(&mut self, change: impl FnOnce(&mut Config)) {
        let Some(i) = self.devices.iter().position(|d| Some(&d.id) == self.selected.as_ref()) else { return };
        let mut config = self.devices[i].config.clone();
        change(&mut config);
        match device::save(&self.paths, &self.devices[i].id, &config) {
            Ok(()) => self.devices[i].config = config,
            Err(e) => self.say(Tone::Bad, "The setting was not saved", e.to_string()),
        }
        self.look_now();
    }

    fn finish_rename(&mut self) {
        let (Some(id), name) = (self.renaming.take(), self.rename.text.trim().to_owned()) else { return };
        if !name.is_empty() {
            self.selected = Some(id);
            self.edit(|c| c.name = name);
        }
    }

    fn open_draft(&mut self) {
        let taken = |n: &str| self.devices.iter().any(|d| d.config.name == n);
        let name = (1..).map(|n| if n == 1 { "Phone".to_owned() } else { format!("Phone {n}") }).find(|n| !taken(n));
        let mut edit = TextEdit::new(name.unwrap_or_default());
        edit.anchor = 0;
        self.draft = Draft {
            open: true,
            name: edit,
            image: self.images.iter().find(|i| i.supported()).map(|i| i.id.clone()),
            picker: SelectState::default(),
            error: None,
        };
    }

    fn create_draft(&mut self) {
        let name = self.draft.name.text.trim().to_owned();
        if name.is_empty() {
            self.draft.error = Some("Give the device a name".into());
            return;
        }
        let Some(image) = self.draft.image.clone() else { return };
        let taken: Vec<u16> = self.devices.iter().map(|d| d.config.port).collect();
        let mut config = Config::new(name, image, device::free_port(&taken));
        if let Some(image) = self.image(&config.image) {
            config.screen = image.screens()[0];
        }
        match device::create(&self.paths, &config) {
            Ok(id) => {
                self.devices.push(Device { id: id.clone(), live_port: config.port, config, status: Status::Off, disk_gb: None });
                self.devices.sort_by_cached_key(|d| d.config.name.to_lowercase());
                self.selected = Some(id);
                self.draft.open = false;
                self.look_now();
            }
            Err(e) => self.draft.error = Some(e.to_string()),
        }
    }

    fn delete(&mut self, tx: &mut Tx) {
        let Some(id) = self.deleting.take() else { return };
        let gone = id.clone();
        let done = move |s: &mut App, result: Result<(), String>| match result {
            Ok(()) => {
                s.devices.retain(|d| d.id != gone);
                s.pictures.remove(&gone);
                s.failures.remove(&gone);
                if s.selected.as_ref() == Some(&gone) {
                    s.selected = s.devices.first().map(|d| d.id.clone());
                }
                s.say(Tone::Good, "Moved to the Trash", "Empty the Trash to free its space");
                s.look_now();
            }
            Err(why) => s.say(Tone::Bad, "The device was not deleted", why),
        };
        match device::deletable(&self.paths, &id) {
            Ok(dir) => {
                let answer = done.clone();
                let asked = tx.trash_paths([dir], move |s: &mut App, r, _| answer(s, r.map_err(|e| e.to_string())));
                if let Err(e) = asked {
                    done(self, Err(e.to_string()));
                }
            }
            Err(why) => done(self, Err(why)),
        }
    }

    fn erase(&mut self, tx: &mut Tx) {
        let Some(id) = self.erasing.take() else { return };
        let gone = id.clone();
        let done = move |s: &mut App, result: Result<(), String>| match result {
            Ok(()) => {
                s.pictures.remove(&gone);
                if let Some(d) = s.devices.iter_mut().find(|d| d.id == gone) {
                    d.disk_gb = None;
                }
                s.say(Tone::Good, "Erased", "It starts as a new device. Its old data is in the Trash");
                s.look_now();
            }
            Err(why) => s.say(Tone::Bad, "The device was not erased", why),
        };
        match device::erasable(&self.paths, &id) {
            Ok(files) if files.is_empty() => done(self, Ok(())),
            Ok(files) => {
                let answer = done.clone();
                let asked = tx.trash_paths(files, move |s: &mut App, r, _| answer(s, r.map_err(|e| e.to_string())));
                if let Err(e) = asked {
                    done(self, Err(e.to_string()));
                }
            }
            Err(why) => done(self, Err(why)),
        }
    }

    fn pick_apk(&mut self, tx: &mut Tx) {
        let options = FileDialogOptions { title: "Install an app".into(), ..Default::default() }.filter("Android app", &["apk"]);
        tx.open_file(options, |s: &mut App, answer, _| match answer {
            Ok(Some(path)) => s.install(&[path]),
            Ok(None) => {}
            Err(e) => s.say(Tone::Bad, "The file could not be opened", e.to_string()),
        });
    }

    fn install(&mut self, files: &[PathBuf]) {
        let apks: Vec<PathBuf> = files.iter().filter(|p| is_apk(p)).cloned().collect();
        let Some(d) = self.current() else { return };
        if apks.is_empty() {
            return self.say(Tone::Bad, "That is not an app", "Drop a file that ends in .apk");
        }
        if !matches!(d.status, Status::On(_)) {
            let name = d.config.name.clone();
            return self.say(Tone::Bad, format!("{name} is not running"), "Start it, then install the app");
        }
        let (id, serial, name) = (d.id.clone(), d.serial(), d.config.name.clone());
        self.installing.insert(id.clone());
        let (paths, Some(handle)) = (self.paths.clone(), self.handle.clone()) else { return };
        std::thread::spawn(move || {
            let file = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let failed = apks.iter().find_map(|p| device::install(&paths, &serial, p).err().map(|e| (file(p), e)));
            let what = if let [one] = &apks[..] { file(one) } else { format!("{} apps", apks.len()) };
            handle.update(move |s, _| {
                s.installing.remove(&id);
                match failed {
                    None => s.say(Tone::Good, format!("Installed {what}"), format!("It is in the app drawer on {name}")),
                    Some((file, why)) => s.say(Tone::Bad, format!("{file} was not installed"), why),
                }
            });
        });
    }
}

fn is_apk(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("apk"))
}

/// Finds the SDK and devices, then keeps an eye on them. Off the UI thread, and only wakes it when something changed.
fn watch(handle: AppHandle<App>, asked: Receiver<()>) {
    let paths = Arc::new(Paths::discover());
    let images = device::system_images(&paths.sdk);
    let mut last = device::devices(&paths, &images);
    let pictures: Vec<_> = last.iter().filter_map(|d| Some((d.id.clone(), device::picture(&paths, &d.id)?))).collect();
    let first = (paths.clone(), images.clone(), last.clone());
    handle.update(move |s, tx| {
        (s.paths, s.images) = (first.0, first.1);
        for (id, png) in pictures {
            s.set_picture(id, png);
        }
        s.set_devices(first.2);
        tx.instant();
    });
    let mut hurry = 0;
    loop {
        let moving = last.iter().any(|d| matches!(d.status, Status::Starting | Status::Stopping));
        let pause = if moving || hurry > 0 { 100 } else { 1000 };
        match asked.recv_timeout(Duration::from_millis(pause)) {
            // Something was just asked of a device: look closely for the next few seconds.
            Ok(()) => hurry = 30,
            Err(RecvTimeoutError::Timeout) => hurry = (hurry - 1).max(0),
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = device::devices(&paths, &images);
        if now != last {
            last = now.clone();
            handle.update(move |s, _| s.set_devices(now));
        }
    }
}

fn on_key(s: &mut App, ev: &KeyEvent, _: &mut Tx) -> bool {
    if rune_kit::shell::is_sidebar_toggle(ev) {
        s.sidebar.toggle();
        return true;
    }
    false
}

fn setup(s: &mut App, waker: Waker) {
    s.cache = Some(ImageCache::new(waker));
}

fn spec() -> AppSpec<App> {
    AppSpec {
        min_size: Some((740.0, 480.0)),
        setup: Some(setup),
        on_key: Some(on_key),
        scenes: view::SCENES,
        ..AppSpec::new("droidvm", (860.0, 640.0), App::new, view::view)
    }
}

fn main() {
    rune::set_app_id("dev.droidvm.launcher");
    let chrome = Chrome { full_size_content: true, traffic_lights: Some((16.0, 25.0)), drag_regions: true };
    let new_device = MenuItem::with_action("New Device…", |s: &mut App, _| s.open_draft())
        .id("new-device")
        .menu("File")
        .key_equivalent("cmd+n".parse().expect("a valid shortcut"));
    let app = rune::App::new(spec()).chrome(chrome).menu_item(new_device);
    let handle = app.handle();
    let (look, asked) = channel();
    let mut asked = Some(asked);
    let watcher = handle.clone();
    app.init(move || App { handle: Some(handle), look: Some(look), ..App::new() })
        .on_ready(move |_| {
            if let Some(asked) = asked.take() {
                let handle = watcher.clone();
                std::thread::spawn(move || watch(handle, asked));
            }
        })
        .run();
}
