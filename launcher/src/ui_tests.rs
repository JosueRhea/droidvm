//! Presses the window's real buttons, without a screen.

use rune::{Env, Key, KeyEvent, Mods, Runtime};

use super::*;

/// A window over an empty devices folder, with one supported system image.
fn window(name: &str) -> Runtime<App> {
    let root = std::env::temp_dir().join(format!("droidvm-ui-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut s = App::new();
    view::sample(&mut s, Status::Off);
    s.paths = Arc::new(Paths { root, ..(*s.paths).clone() });
    s.devices.clear();
    s.selected = None;
    let mut rt = Runtime::new(s, view::view, (860.0, 1300.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt
}

fn settle(rt: &mut Runtime<App>) {
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
}

fn press(rt: &mut Runtime<App>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is not on screen"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

fn on_disk(rt: &Runtime<App>) -> Vec<Device> {
    device::devices(&rt.state.paths, &rt.state.images)
}

#[test]
fn creates_a_device_and_changes_its_settings() {
    let mut rt = window("create");
    press(&mut rt, "empty-new");
    press(&mut rt, "draft-create");
    let made = on_disk(&rt);
    assert_eq!(made.len(), 1);
    assert_eq!(made[0].config, Config::new("Phone", "37", 5601));
    assert_eq!(rt.state.selected.as_deref(), Some("phone"));
    assert!(!rt.state.draft.open);

    press(&mut rt, "memory-2");
    press(&mut rt, "rate-1");
    press(&mut rt, "window");
    press(&mut rt, "space-1");
    press(&mut rt, "sound");
    press(&mut rt, "microphone");
    let c = on_disk(&rt)[0].config.clone();
    assert_eq!((c.ram_mb, c.full_rate, c.headless), (4096, false, true));
    assert_eq!((c.data_gb, c.sound, c.microphone), (32, false, true));

    // The suggested name moves on, and so does the adb port.
    press(&mut rt, "new-device");
    press(&mut rt, "draft-create");
    let ports: Vec<_> = on_disk(&rt).iter().map(|d| (d.config.name.clone(), d.config.port)).collect();
    assert_eq!(ports, [("Phone".to_owned(), 5601), ("Phone 2".to_owned(), 5603)]);
    std::fs::remove_dir_all(&rt.state.paths.root).unwrap();
}

#[test]
fn a_device_needs_a_name() {
    let mut rt = window("name");
    press(&mut rt, "empty-new");
    rt.update(|s, _| s.draft.name = TextEdit::new("   "));
    settle(&mut rt);
    press(&mut rt, "draft-create");
    assert!(rt.state.draft.open && rt.state.draft.error.is_some());
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
    settle(&mut rt);
    assert!(!rt.state.draft.open);
    assert!(on_disk(&rt).is_empty());
    std::fs::remove_dir_all(&rt.state.paths.root).unwrap();
}

#[test]
fn a_running_device_cannot_be_deleted_or_started_twice() {
    let mut rt = window("running");
    rt.update(|s, _| view::sample(s, Status::On(2.8)));
    settle(&mut rt);
    press(&mut rt, "delete");
    assert!(rt.state.deleting.is_none());
    rt.update(|s, _| s.start("phone"));
    assert!(rt.state.launching.is_empty());

    rt.update(|s, _| view::sample(s, Status::Off));
    settle(&mut rt);
    press(&mut rt, "delete");
    assert_eq!(rt.state.deleting.as_deref(), Some("phone"));
    press(&mut rt, "delete-cancel");
    assert!(rt.state.deleting.is_none());
    press(&mut rt, "power");
    assert!(rt.state.launching.contains("phone"));
}

#[test]
fn a_tv_gets_a_wide_screen() {
    let mut rt = window("tv");
    press(&mut rt, "empty-new");
    rt.update(|s, _| s.draft.image = Some("33".into()));
    settle(&mut rt);
    press(&mut rt, "draft-create");
    assert_eq!(on_disk(&rt)[0].config.screen.id, "tv");
    std::fs::remove_dir_all(&rt.state.paths.root).unwrap();
}

#[test]
fn a_device_is_erased_only_after_asking() {
    let mut rt = window("erase");
    rt.update(|s, _| view::sample(s, Status::On(2.8)));
    settle(&mut rt);
    press(&mut rt, "erase");
    assert!(rt.state.erasing.is_none());
    rt.update(|s, _| view::sample(s, Status::Off));
    settle(&mut rt);
    press(&mut rt, "erase");
    assert_eq!(rt.state.erasing.as_deref(), Some("phone"));
    press(&mut rt, "erase-cancel");
    assert!(rt.state.erasing.is_none() && rt.state.devices[0].disk_gb == Some(10));
}

#[test]
fn only_apks_are_installed_and_only_on_a_running_device() {
    let mut rt = window("install");
    rt.update(|s, _| {
        view::sample(s, Status::Off);
        s.install(&["a.apk".into()]);
    });
    assert_eq!(rt.state.note.as_ref().unwrap().title, "Phone is not running");
    rt.update(|s, _| {
        view::sample(s, Status::On(2.8));
        s.install(&["notes.txt".into()]);
    });
    assert_eq!(rt.state.note.as_ref().unwrap().title, "That is not an app");
    assert!(rt.state.installing.is_empty());
    rt.update(|s, _| s.install(&["notes.txt".into(), "Demo.APK".into()]));
    assert!(rt.state.installing.contains("phone"));
}

#[test]
fn every_scene_draws() {
    for (name, scene) in view::SCENES {
        let mut s = App::new();
        scene(&mut s);
        let mut rt = Runtime::new(s, view::view, (640.0, 480.0), Env::new(false, 2.0));
        settle(&mut rt);
        assert!(rt.find("new-device").is_some(), "{name}");
    }
}
