//! What the window shows.

use rune::tok::TextStyle;
use rune::{Color, Cx, El, Icon, SurfaceFit, TextEdit, Tx, col, el, icon, row, spacer, text};
use rune_kit::shell::{RowStatus, Sidebar, SidebarRow, SidebarToggle, SplitView, Toolbar};
use rune_kit::*;

use droidvm_launcher::device::{self, Device, SCREENS, Status, SystemImage};
use crate::{App, PICTURE, Tone};

const TITLE: TextStyle = TextStyle::new(22.0, 620.0);
const COLUMN: f32 = 620.0;
/// Line height of a setting's description, which often takes two lines.
const DETAIL_LINE: f32 = 15.0;

const MEMORY: [(u32, &str); 4] = [(2048, "2 GB"), (3072, "3 GB"), (4096, "4 GB"), (6144, "6 GB")];
const SPACE: [(u32, &str); 4] = [(10, "10"), (32, "32"), (64, "64"), (128, "128")];
const CORES: [(u32, &str); 4] = [(2, "2"), (4, "4"), (6, "6"), (8, "8")];

static PHONE: Icon = Icon {
    name: "launcher-phone",
    view: 16.0,
    body: r#"<rect x="4.25" y="1.75" width="7.5" height="12.5" rx="1.75" stroke="currentColor" stroke-width="1.2" fill="none"/><path d="M7 12H9" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"/>"#,
};
static PLAY: Icon = Icon {
    name: "launcher-play",
    view: 16.0,
    body: r#"<path d="M5 3.4V12.6L12.4 8Z" fill="currentColor" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round"/>"#,
};
static STOP: Icon = Icon {
    name: "launcher-stop",
    view: 16.0,
    body: r#"<rect x="4" y="4" width="8" height="8" rx="1.5" fill="currentColor"/>"#,
};

pub fn view(s: &App, cx: &mut Cx<App>) -> El {
    let k = Kit::neutral(cx.system_dark());
    let mut layer = Vec::new();
    let main = match s.current() {
        _ if !s.loaded => el(),
        Some(d) => page(s, d, &k, &mut layer),
        None => empty(s, &k),
    };
    let main = col()
        .key("main")
        .w_full()
        .h_full()
        .child(main)
        .on_drop_files(|s: &mut App, files, _| {
            s.dropping = false;
            s.install(files);
        })
        .on_drop_hover(|s: &mut App, over, _| s.dropping = over);
    let split = SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut App| &mut s.sidebar, sidebar(s, &k))
        .toolbar(Toolbar::new().label("Device"))
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(18.0, 10.0)
        .sidebar_toggle(SidebarToggle::new().size(ControlSize::Large).past_lights(16.0).edge(18.0).gap(4.0).in_header())
        .main_min_width(400.0)
        .reduced_motion(cx.is_reduced_motion())
        .build(&k);
    new_device(s, &k, &mut layer);
    delete_device(s, &k, &mut layer);
    erase_device(s, &k, &mut layer);
    if let Some(n) = &s.note {
        let glyph = if n.tone == Tone::Good { &glyphs::CIRCLE_CHECK } else { &glyphs::WARNING };
        let mut toast = Toast::new(format!("note-{}", n.seq), n.title.clone()).icon(&k, glyph).on_close(|s: &mut App| s.note = None);
        if !n.detail.is_empty() {
            toast = toast.description(n.detail.clone());
        }
        layer.push(ToastRegion::new().toast(toast.build(&k)).build(&k));
    }
    rune_kit::root(split, layer)
}

fn status_words(status: Status) -> &'static str {
    match status {
        Status::Off => "Off",
        Status::Starting => "Starting…",
        Status::On(_) => "Running",
        Status::Stopping => "Shutting down…",
    }
}

fn dot(color: Color) -> El {
    el().size(8.0, 8.0).radius(4.0).fill(color)
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

fn sidebar(s: &App, k: &Kit) -> El {
    let mut sb = Sidebar::new().label("Devices").inset(0.0).header_gap(4.0).header_padding(0.0, 12.0).row_gap(2.0).header(
        SidebarRow::new("New device")
            .icon(&glyphs::PLUS)
            .detail("⌘N")
            .height(32.0)
            .on_select(|s: &mut App, _| s.open_draft())
            .build(k)
            .key("new-device"),
    );
    for d in &s.devices {
        let id = d.id.clone();
        let status = s.status(d);
        let release = s.image(&d.config.image).map_or("Android".to_owned(), SystemImage::title);
        let mut r = SidebarRow::new(d.config.name.clone())
            .icon(&PHONE)
            .subtitle(format!("{release} · {}", status_words(status)))
            .height(45.0)
            .selected(s.selected.as_ref() == Some(&d.id))
            .on_select({
                let id = id.clone();
                move |s: &mut App, _| s.selected = Some(id.clone())
            })
            .on_double_click({
                let id = id.clone();
                move |s: &mut App, _| {
                    let Some(name) = s.device(&id).map(|d| d.config.name.clone()) else { return };
                    s.rename = TextEdit::new(name);
                    s.rename.anchor = 0;
                    s.rename.focused = true;
                    s.renaming = Some(id.clone());
                }
            });
        r = match status {
            Status::Off => r,
            Status::On(_) => r.trailing(dot(k.c.success.icon)),
            Status::Starting | Status::Stopping => r.status(RowStatus::Busy),
        };
        if s.renaming.as_ref() == Some(&d.id) {
            r = r.renaming(
                &s.rename,
                |s: &mut App| &mut s.rename,
                |s: &mut App, _| s.finish_rename(),
                |s: &mut App, _| s.renaming = None,
            );
        }
        sb = sb.child(r.build(k).key(format!("device-{id}")));
    }
    sb.build(k)
}

// ---------------------------------------------------------------------------
// One device
// ---------------------------------------------------------------------------

fn page(s: &App, d: &Device, k: &Kit, layer: &mut Vec<El>) -> El {
    let status = s.status(d);
    let mut body = col().key(format!("page-{}", d.id)).w_full().max_w(COLUMN).gap(28.0);
    if let Some(problem) = setup_problem(s, d) {
        body = body.child(problem.build(k).key("problem"));
    }
    if let Some(why) = s.failures.get(&d.id) {
        let id = d.id.clone();
        body = body.child(
            Callout::danger()
                .title(format!("{} did not start", d.config.name))
                .description(why.clone())
                .wrap_anywhere()
                .on_close(move |s: &mut App| drop(s.failures.remove(&id)))
                .build(k)
                .key("failure"),
        );
    }
    body = body.child(hero(s, d, status, k)).child(settings(s, d, status, k, layer)).child(danger(d, status, k));
    col()
        .key("scroll")
        .w_full()
        .grow(1.0)
        .scroll(Default::default())
        .items_center()
        .px(28.0)
        .pt(4.0)
        .pb(28.0)
        .child(body)
}

/// Something missing on this Mac that stops any device from starting.
fn setup_problem(s: &App, d: &Device) -> Option<Callout> {
    if s.paths.droidvm.is_none() {
        return Some(Callout::warning().title("droidvm is not built yet").description("Run scripts/launcher.sh in the droidvm folder once."));
    }
    match s.image(&d.config.image) {
        Some(i) if i.supported() => None,
        Some(i) => Some(Callout::warning().title(format!("{} does not run in droidvm", i.title())).description("droidvm runs Android 7 and newer. Make a device with a newer system image.")),
        None => Some(
            Callout::warning()
                .title("This device's Android system image is missing")
                .description("Install it again in Android Studio's SDK Manager, in its arm64 version."),
        ),
    }
}

fn hero(s: &App, d: &Device, status: Status, k: &Kit) -> El {
    let c = &k.c;
    let image = s.image(&d.config.image);
    let (ink, words) = match status {
        Status::Off => (c.icon_faint, "Off".to_owned()),
        Status::On(secs) => (c.success.icon, format!("Running · started in {secs:.1} s")),
        moving => (c.warning.icon, status_words(moving).to_owned()),
    };
    let system = image.map_or("System image missing".to_owned(), |i| format!("{} · {}", i.title(), i.detail()));
    let mut info = col()
        .key("info")
        .grow(1.0)
        .shrink()
        .gap(6.0)
        .child(text(d.config.name.clone()).key("name").font(TITLE).color(c.text_base))
        .child(text(system).key("system").font(k.ty.ui).color(c.text_muted))
        .child(row().key("status").gap(7.0).center_y().child(dot(ink)).child(text(words).key("status-text").font(k.ty.ui).color(c.text_base)))
        .child(el().h(10.0))
        .child(actions(s, d, status, k));
    if let Status::On(_) = status {
        let command = format!("adb -s {} shell", d.serial());
        info = info.child(el().h(6.0)).child(
            row()
                .key("adb")
                .gap(4.0)
                .center_y()
                .child(text(command.clone()).font(k.ty.mono).color(c.text_muted))
                .child(
                    IconButton::new(&glyphs::COPY)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Copy the adb command")
                        .help("Copy")
                        .on_press(move |_: &mut App, tx: &mut Tx| tx.copy(command.clone()))
                        .build(k)
                        .key("copy-adb"),
                ),
        );
        let hint = if s.dropping { "Drop to install" } else { "You can also drop an .apk anywhere here to install it." };
        info = info.child(text(hint).key("drop-hint").font(k.ty.small).color(if s.dropping { c.text_accent } else { c.text_faint }).wrap());
    }
    row().key("hero").w_full().gap(24.0).items_start().child(picture(s, d, status, k)).child(info)
}

/// The device's last picture in a frame of its own proportions.
fn picture(s: &App, d: &Device, status: Status, k: &Kit) -> El {
    let c = &k.c;
    let screen = d.config.screen;
    // A wide screen gets the same length in the other direction, or no room is left for the words next to it.
    let scale = PICTURE / screen.width.max(screen.height) as f32;
    let (width, height) = ((screen.width as f32 * scale).round(), (screen.height as f32 * scale).round());
    let mut frame = row()
        .key("picture")
        .size(width, height)
        .radius(14.0)
        .clip_rounded(14.0)
        .fill(c.layer_02)
        .border(1.0, c.border_base)
        .center()
        .role("img")
        .label(format!("Screen of {}", d.config.name));
    match s.pictures.get(&d.id) {
        Some(image) => {
            frame = frame.pixels_fit(image.pixels(), SurfaceFit::Fit);
            if !matches!(status, Status::On(_)) {
                frame = frame.opacity(0.45);
            }
        }
        None => frame = frame.child(icon(&PHONE, 28.0).color(c.icon_faint)),
    }
    frame
}

fn actions(s: &App, d: &Device, status: Status, k: &Kit) -> El {
    let id = d.id.clone();
    let can_start = setup_problem(s, d).is_none();
    let main = match status {
        Status::Off => Button::new("Start")
            .variant(ButtonVariant::Contrast)
            .leading_with(|ink| icon(&PLAY, 14.0).color(ink))
            .disabled(!can_start)
            .on_press(move |s: &mut App| s.start(&id)),
        Status::Starting => Button::new("Starting…").variant(ButtonVariant::Neutral).leading(Spinner::new().size(14.0).build(k)).disabled(true),
        Status::On(_) => Button::new("Shut down")
            .variant(ButtonVariant::Neutral)
            .leading_with(|ink| icon(&STOP, 14.0).color(ink))
            .on_press(move |s: &mut App| s.stop(&id)),
        Status::Stopping => Button::new("Force off")
            .variant(ButtonVariant::Neutral)
            .help("Cuts the power. Android may lose what it was still writing.")
            .on_press(move |s: &mut App| s.stop(&id)),
    };
    let mut r = row().key("actions").gap(8.0).flex_wrap().child(main.control_size(ControlSize::Large).build(k).key("power"));
    if let Status::On(_) = status {
        let busy = s.installing.contains(&d.id);
        let label = if busy { "Installing…" } else { "Install app…" };
        let mut b = Button::new(label).variant(ButtonVariant::Outline).control_size(ControlSize::Large).disabled(busy);
        if busy {
            b = b.leading(Spinner::new().size(14.0).build(k));
        }
        r = r.child(b.on_press(|s: &mut App, tx: &mut Tx| s.pick_apk(tx)).build(k).key("install"));
    }
    let log = device::log_path(&s.paths, &d.id);
    r.child(
        Button::new("Log")
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Large)
            .help("Open droidvm's log of the latest run")
            .on_press(move |s: &mut App, tx: &mut Tx| {
                if !log.is_file() || tx.open_path(&log).is_err() {
                    s.say(Tone::Bad, "There is no log yet", "It appears once the device has been started from here");
                }
            })
            .build(k)
            .key("log"),
    )
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

fn settings(s: &App, d: &Device, status: Status, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &d.config;
    let pick = |options: &[(u32, &str)], now: u32| options.iter().position(|(v, _)| *v == now);
    let labels = |options: &[(u32, &'static str)]| options.iter().map(|(_, l)| *l).collect::<Vec<_>>();
    let host = std::thread::available_parallelism().map_or(8, |n| n.get() as u32);
    let mut screens = s.image(&c.image).map_or(SCREENS.to_vec(), SystemImage::screens);
    // One taken over from Android Studio can have a size of its own. Once another is chosen, it is gone.
    if !screens.contains(&c.screen) {
        screens.insert(0, c.screen);
    }
    let screens = screens.iter().map(|p| SelectOption::new(p.id, p.name).detail(format!("{} × {}", p.width, p.height)));
    let screen = Select::options("screen", screens)
        .label("Screen")
        .appearance(SelectAppearance::Field)
        .width(220.0)
        .current(Some(c.screen.id))
        .open_state(&s.screen_picker, |s: &mut App| &mut s.screen_picker)
        .on_choose(|s: &mut App, id: &str, _| {
            if let Some(p) = SCREENS.into_iter().find(|p| p.id == id) {
                s.edit(|c| c.screen = p);
            }
        })
        .build(k, layer);
    let mut cores = choice("cores", &labels(&CORES), pick(&CORES, c.cpus)).label("Processor cores");
    for (i, (n, _)) in CORES.iter().enumerate().filter(|(_, (n, _))| *n > host) {
        cores = cores.segment_aria_disabled(i, true).help(i, format!("This Mac has {host} cores, fewer than {n}"));
    }
    let rows = vec![
        setting(k, "screen-row", "Screen", &format!("{} × {} pixels. You can resize the window freely.", c.screen.width, c.screen.height), screen),
        setting(
            k,
            "rate-row",
            "Smoothness",
            "Match the display for up to 120 frames a second. 60 uses less power.",
            choice("rate", &["Match display", "60 fps"], Some(!c.full_rate as usize))
                .label("Smoothness")
                
                .on_pick(|s: &mut App, i, _| s.edit(|c| c.full_rate = i == 0))
                .build(k),
        ),
        setting(
            k,
            "memory-row",
            "Memory",
            "3 GB suits most apps. Your Mac shares this memory while the device runs.",
            choice("memory", &labels(&MEMORY), pick(&MEMORY, c.ram_mb))
                .label("Memory")
                
                .on_pick(|s: &mut App, i, _| s.edit(|c| c.ram_mb = MEMORY[i].0))
                .build(k),
        ),
        setting(
            k,
            "cores-row",
            "Processor cores",
            "More cores help with builds and busy apps.",
            cores.on_pick(move |s: &mut App, i, _| if CORES[i].0 <= host { s.edit(|c| c.cpus = CORES[i].0) }).build(k),
        ),
        setting(k, "space-row", "Space for apps, in GB", &space_words(d), choice("space", &labels(&SPACE), pick(&SPACE, c.data_gb)).label("Space for apps").on_pick(|s: &mut App, i, _| s.edit(|c| c.data_gb = SPACE[i].0)).build(k)),
        setting(
            k,
            "sound-row",
            "Sound",
            "Plays through your Mac's current output.",
            Switch::new(c.sound).label("Sound").hide_label().on_toggle(|s: &mut App| s.edit(|c| c.sound = !c.sound)).build(k).key("sound"),
        ),
        setting(
            k,
            "microphone-row",
            "Microphone",
            "Lets Android hear your Mac's microphone. Otherwise it records silence.",
            Switch::new(c.microphone).label("Microphone").hide_label().on_toggle(|s: &mut App| s.edit(|c| c.microphone = !c.microphone)).build(k).key("microphone"),
        ),
        setting(
            k,
            "window-row",
            "Show a window",
            "Turn off to run tests over adb with nothing on screen.",
            Switch::new(!c.headless).label("Show a window").hide_label().on_toggle(|s: &mut App| s.edit(|c| c.headless = !c.headless)).build(k).key("window"),
        ),
    ];
    let note = if status == Status::Off { "" } else { "Changes apply the next time the device starts." };
    section(k, "settings", "Settings", note, rows)
}

fn space_words(d: &Device) -> String {
    match d.disk_gb {
        Some(now) if now != d.config.data_gb => format!("It has {now} GB now. Erase the device below to give it {} GB.", d.config.data_gb),
        _ => "Takes up room on your Mac only as it fills.".into(),
    }
}

/// A row of options whose segments are keyed `memory-0`, `memory-1` and so on.
fn choice(key: &str, labels: &[&str], now: Option<usize>) -> SegmentedControl {
    let control = SegmentedControl::new(labels, now).key(key).width(Some(220.0));
    (0..labels.len()).fold(control, |c, i| c.segment_key(i, format!("{key}-{i}")))
}

fn danger(d: &Device, status: Status, k: &Kit) -> El {
    let id = d.id.clone();
    let delete = Button::new("Delete…").variant(ButtonVariant::Danger).disabled(status != Status::Off).on_press(move |s: &mut App| s.deleting = Some(id.clone()));
    let why = if status == Status::Off { "Removes its apps and data." } else { "Shut the device down first." };
    let id = d.id.clone();
    let show = Button::new("Show").variant(ButtonVariant::Neutral).on_press(move |s: &mut App, tx: &mut Tx| {
        if let Err(e) = tx.reveal_path(s.paths.root.join(&id)) {
            s.say(Tone::Bad, "Finder could not show the folder", e.to_string());
        }
    });
    let id = d.id.clone();
    let erase = Button::new("Erase…").variant(ButtonVariant::Danger).disabled(status != Status::Off).on_press(move |s: &mut App| s.erasing = Some(id.clone()));
    let erased = if status == Status::Off { "Starts over with no apps or data. Its settings stay." } else { "Shut the device down first." };
    let rows = vec![
        setting(k, "files-row", "Files", "Its disks and settings, in Finder.", show.build(k).key("reveal")),
        setting(k, "erase-row", "Erase this device", erased, erase.build(k).key("erase")),
        setting(k, "delete-row", "Delete this device", why, delete.build(k).key("delete")),
    ];
    section(k, "storage", "Storage", "", rows)
}

fn section(k: &Kit, key: &str, title: &str, note: &str, rows: Vec<El>) -> El {
    let c = &k.c;
    let mut list = col().key("rows").w_full();
    for (i, r) in rows.into_iter().enumerate() {
        if i > 0 {
            list = list.child(el().key(format!("line-{i}")).h(1.0).w_full().fill(c.border_muted));
        }
        list = list.child(r);
    }
    let head = row()
        .key("head")
        .w_full()
        .center_y()
        .gap(12.0)
        .child(text(title.to_owned()).font(k.ty.ui_medium).color(c.text_base))
        .child(spacer())
        .child(text(note.to_owned()).font(k.ty.small).color(c.text_muted));
    col()
        .key(key)
        .w_full()
        .gap(8.0)
        .child(head)
        .child(col().key("card").w_full().px(16.0).radius(k.radius.lg).fill(c.layer_01).border(1.0, c.border_muted).child(list))
}

fn setting(k: &Kit, key: &str, title: &str, detail: &str, control: El) -> El {
    row().key(key).w_full().py(12.0).gap(16.0).center_y().child(
        col()
            .key("copy")
            .grow(1.0)
            .shrink()
            .gap(2.0)
            .child(text(title.to_owned()).font(k.ty.ui_medium).color(k.c.text_base))
            .child(text(detail.to_owned()).font(k.ty.small.lh(DETAIL_LINE)).color(k.c.text_muted).wrap()),
    ).child(control)
}

// ---------------------------------------------------------------------------
// No devices, and dialogs
// ---------------------------------------------------------------------------

fn empty(s: &App, k: &Kit) -> El {
    let c = &k.c;
    let ready = s.images.iter().any(SystemImage::supported);
    let (title, detail) = if ready {
        ("No devices yet", "Make one and it starts in a few seconds.")
    } else {
        ("No Android is installed", "Install an arm64 system image of Android 7 or newer in Android Studio's SDK Manager, then open the launcher again.")
    };
    let mut body = col()
        .key("empty")
        .max_w(320.0)
        .gap(6.0)
        .items_center()
        .child(icon(&PHONE, 32.0).color(c.icon_faint))
        .child(el().h(4.0))
        .child(text(title).font(k.ty.body_medium).color(c.text_base))
        .child(text(detail).font(k.ty.ui).color(c.text_muted).wrap().align(rune::Align::Center));
    if ready {
        body = body.child(el().h(8.0)).child(
            Button::new("New device").variant(ButtonVariant::Contrast).control_size(ControlSize::Large).on_press(|s: &mut App| s.open_draft()).build(k).key("empty-new"),
        );
    }
    col().w_full().grow(1.0).center().child(body)
}

fn new_device(s: &App, k: &Kit, layer: &mut Vec<El>) {
    let d = &s.draft;
    let mut lists = Vec::new();
    let options = s.images.iter().map(|i| {
        let detail = match i.supported() {
            true if i.tried() => i.detail(),
            true => format!("{} · not tested", i.detail()),
            false => format!("API {} · does not run in droidvm", i.api),
        };
        SelectOption::new(i.id.clone(), i.title()).detail(detail).disabled(!i.supported())
    });
    let system = Select::options("draft-image", options)
        .label("Android version")
        .placeholder("No Android image installed")
        .appearance(SelectAppearance::Field)
        .fill()
        .current(d.image.as_deref())
        .open_state(&d.picker, |s: &mut App| &mut s.draft.picker)
        .on_choose(|s: &mut App, id: &str, _| s.draft.image = Some(id.to_owned()))
        .build(k, &mut lists);
    let name = TextInput::new(&d.name)
        .label("Name")
        .placeholder("Phone")
        .width(Some(368.0))
        .autofocus()
        .invalid(d.error.is_some())
        .on_edit(|s: &mut App| &mut s.draft.name)
        .on_change(|s: &mut App, _| s.draft.error = None)
        .on_submit(|s: &mut App, _| s.create_draft())
        .build(k)
        .key("draft-name");
    let body = col()
        .key("draft")
        .w_full()
        .px(16.0)
        .pb(16.0)
        .gap(16.0)
        .child(Field::new().label("Name").error_opt(d.error.clone()).control(name).build(k))
        .child(Field::new().label("Android version").control(system).build(k));
    let buttons = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(|s: &mut App| s.draft.open = false).build(k).key("draft-cancel"))
        .child(Button::new("Create").variant(ButtonVariant::Contrast).disabled(d.image.is_none()).on_press(|s: &mut App| s.create_draft()).build(k).key("draft-create"));
    Dialog::new("new-device-dialog", "New device")
        .width(400.0)
        .fit()
        .open(d.open)
        .on_close(|s: &mut App| s.draft.open = false)
        .child(body)
        .footer(buttons)
        .build(k, layer);
    layer.append(&mut lists);
}

fn delete_device(s: &App, k: &Kit, layer: &mut Vec<El>) {
    let name = s.deleting.as_ref().and_then(|id| s.device(id)).map_or("", |d| d.config.name.as_str());
    let buttons = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(|s: &mut App| s.deleting = None).build(k).key("delete-cancel"))
        .child(Button::new("Move to Trash").variant(ButtonVariant::Danger).on_press(|s: &mut App, tx: &mut Tx| s.delete(tx)).build(k).key("delete-confirm"));
    Dialog::new("delete-dialog", format!("Delete {name}?"))
        .description("Its apps, accounts and files go to the Trash. You can put the folder back until you empty it.")
        .width(400.0)
        .fit()
        .open(s.deleting.is_some())
        .on_close(|s: &mut App| s.deleting = None)
        .footer(buttons)
        .build(k, layer);
}

fn erase_device(s: &App, k: &Kit, layer: &mut Vec<El>) {
    let device = s.erasing.as_ref().and_then(|id| s.device(id));
    let name = device.map_or("", |d| d.config.name.as_str());
    let size = device.map_or(0, |d| d.config.data_gb);
    let buttons = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(|s: &mut App| s.erasing = None).build(k).key("erase-cancel"))
        .child(Button::new("Erase").variant(ButtonVariant::Danger).on_press(|s: &mut App, tx: &mut Tx| s.erase(tx)).build(k).key("erase-confirm"));
    Dialog::new("erase-dialog", format!("Erase {name}?"))
        .description(format!("Its apps, accounts and files go to the Trash. The next start makes a new device with {size} GB of space."))
        .width(400.0)
        .fit()
        .open(s.erasing.is_some())
        .on_close(|s: &mut App| s.erasing = None)
        .footer(buttons)
        .build(k, layer);
}

// ---------------------------------------------------------------------------
// Fixed states for `--snap out.png --scene NAME` and the tests
// ---------------------------------------------------------------------------

type Scene = (&'static str, fn(&mut App));

pub const SCENES: &[Scene] = &[
    ("off", |s| sample(s, Status::Off)),
    ("running", |s| sample(s, Status::On(2.81))),
    ("starting", |s| sample(s, Status::Starting)),
    ("stopping", |s| sample(s, Status::Stopping)),
    ("failed", |s| {
        sample(s, Status::Off);
        s.failures.insert("phone".into(), "No space left on device".into());
    }),
    ("new", |s| {
        sample(s, Status::Off);
        s.open_draft();
    }),
    ("delete", |s| {
        sample(s, Status::Off);
        s.deleting = Some("phone".into());
    }),
    ("erase", |s| {
        sample(s, Status::Off);
        s.devices[0].config.data_gb = 32;
        s.erasing = Some("phone".into());
    }),
    ("tv", |s| {
        sample(s, Status::On(6.02));
        s.selected = Some("tv".into());
    }),
    ("note", |s| {
        sample(s, Status::On(2.81));
        s.say(Tone::Good, "Installed demo.apk", "It is in the app drawer on Phone");
    }),
    ("empty", |s| {
        sample(s, Status::Off);
        s.devices.clear();
        s.selected = None;
    }),
    ("no-image", |s| {
        sample(s, Status::Off);
        s.devices.clear();
        s.images.clear();
        s.selected = None;
    }),
];

pub fn sample(s: &mut App, status: Status) {
    let image = |id: &str, release: &str, api: &str, flavour| SystemImage { id: id.into(), release: release.into(), api: api.into(), flavour };
    s.paths = std::sync::Arc::new(device::Paths { droidvm: Some("droidvm".into()), adb: Some("adb".into()), ..Default::default() });
    s.images = vec![image("37", "17", "37.2", "Google Play"), image("33", "13", "33", "Android TV"), image("30", "11", "30", "Google APIs"), image("19", "4.4", "19", "AOSP")];
    let make = |id: &str, name: &str, port, status| Device { id: id.into(), config: device::Config::new(name, "37", port), status, live_port: port, disk_gb: Some(10) };
    s.devices = vec![make("phone", "Phone", 5601, status), make("tablet", "Test tablet", 5603, Status::Off)];
    s.devices[1].config.screen = SCREENS[2];
    let mut tv = make("tv", "TV", 5605, status);
    (tv.config.image, tv.config.screen) = ("33".into(), SCREENS[3]);
    s.devices.push(tv);
    s.selected = Some("phone".into());
    s.loaded = true;
}
