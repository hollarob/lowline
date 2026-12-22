//! The menu as text: `[x]` a checkmark, `(!)` a warning, `-` an entry that cannot be clicked, `>` a
//! submenu, and the second line behind `|`.

use lowline::core::config::{Edit, PluginId};
use lowline::core::menu::*;
use lowline::core::plan::{DeviceInfo, LaneState, Reason};

fn scarlett() -> DeviceInfo {
    DeviceInfo {
        object: 1,
        uid: "secret-uid".into(),
        name: "Scarlett 18i8 USB".into(),
        inputs: 20,
        outputs: 8,
        rate: 48_000.0,
        buffer: 16,
        buffer_range: (15, 4096),
        rates: vec![48_000.0],
        input_latency: 100,
        output_latency: 76,
        problem: None,
    }
}

fn device(info: Result<DeviceInfo, Reason>) -> DeviceView {
    DeviceView { alias: "scarlett".into(), label: "Scarlett".into(), info }
}

fn running(faults: u64, missing: Vec<Reason>) -> LaneState {
    LaneState::Running { milliseconds: 4.333, load: 0.05, faults, missing }
}

fn lane(name: &str, state: LaneState, plugins: Vec<PluginView>) -> LaneView {
    LaneView { name: name.into(), on: state != LaneState::Off, state, plugins }
}

fn soundid(bypass: bool) -> PluginView {
    PluginView { bypass, loaded: Some(Ok("SoundID Reference".into())), refused: None }
}

fn failed(reason: Reason) -> PluginView {
    PluginView { bypass: false, loaded: Some(Err(reason)), refused: None }
}

fn missing_plugin() -> Reason {
    Reason::PluginMissing(PluginId::parse("aufx/PSTj/SoWp").unwrap())
}

fn view(lanes: Vec<LaneView>) -> View {
    let runs = lanes.iter().any(|l| matches!(l.state, LaneState::Running { .. }));
    View { lanes, dropouts: runs.then_some(0), ..View::default() }
}

fn write(item: &Item, depth: usize, text: &mut String) {
    let depth = depth + usize::from(item.indented);
    *text += &"    ".repeat(depth);
    if item.action.is_none() && item.submenu.is_empty() {
        *text += "- ";
    }
    for (is, mark) in [(item.warning, "(!) "), (item.checked, "[x] ")] {
        *text += if is { mark } else { "" };
    }
    *text += &item.title;
    if !item.subtitle.is_empty() {
        *text += &format!(" | {}", item.subtitle);
    }
    *text += if item.submenu.is_empty() { "\n" } else { " >\n" };
    item.submenu.iter().for_each(|entry| write(entry, depth + 1, text));
}

/// Without the last group, which is always the same.
fn text(view: &View) -> String {
    let mut groups = menu(view, true);
    let mut last = String::new();
    groups.pop().unwrap().iter().for_each(|item| write(item, 0, &mut last));
    assert_eq!(last, "Edit Configuration…\n[x] Open at Login\nQuit Lowline\n");
    let texts = groups.iter().map(|group| {
        let mut text = String::new();
        group.iter().for_each(|item| write(item, 0, &mut text));
        text
    });
    texts.collect::<Vec<_>>().join("---\n")
}

/// All entries, also those of submenus.
fn items(view: &View) -> Vec<Item> {
    let items = menu(view, false).into_iter().flatten();
    items.flat_map(|item| [vec![item.clone()], item.submenu].concat()).collect()
}

fn action(view: &View, title: &str) -> Action {
    let item = items(view).into_iter().find(|item| item.title == title);
    item.unwrap_or_else(|| panic!("no {title}")).action.unwrap()
}

#[test]
fn everything_runs() {
    let lanes = vec![
        lane("Speakers", running(0, vec![]), vec![soundid(false)]),
        lane("Phones 2", LaneState::Off, vec![soundid(false)]),
    ];
    let mut view = view(lanes);
    view.devices = vec![device(Ok(scarlett()))];
    let expected = "\
[x] Speakers | 4.3 ms
    SoundID Reference…
    Bypass SoundID Reference
Phones 2 | Off
---
Scarlett 18i8 USB | 48 kHz, 16 frames >
    - Buffer Size
    [x] 16 frames (4.3 ms)
    32 frames (5.0 ms)
    64 frames (6.3 ms)
    128 frames (9.0 ms)
- No Dropouts
";
    assert_eq!(text(&view), expected);
    assert_eq!(icon(&view), Icon::Running);

    let enabled = |lane: &str, on| Action::Edit(Edit::Enabled { lane: lane.into(), on });
    assert_eq!(action(&view, "Speakers"), enabled("Speakers", false));
    assert_eq!(action(&view, "Phones 2"), enabled("Phones 2", true));
    assert_eq!(action(&view, "SoundID Reference…"), Action::Window("Speakers".into(), 0));
    let bypass = Edit::Bypass { lane: "Speakers".into(), slot: 0, on: true };
    assert_eq!(action(&view, "Bypass SoundID Reference"), Action::Edit(bypass));
    let buffer = Edit::Buffer { device: "scarlett".into(), frames: 32 };
    assert_eq!(action(&view, "32 frames (5.0 ms)"), Action::Edit(buffer));
    assert_eq!(action(&view, "Open at Login"), Action::Login(true));
    assert!(items(&view).iter().all(|item| item.tooltip.is_empty()));
}

#[test]
fn dropouts_and_missing_outputs() {
    let gone = || vec![Reason::NotConnected("Kitchen".into())];
    let mut view = view(vec![
        lane("A", running(1, vec![]), vec![]),
        lane("B", running(3, gone()), vec![]),
        lane("C", running(0, gone()), vec![]),
        lane("D", running(0, vec![Reason::NoOutput("Kitchen".into(), 3)]), vec![]),
    ]);
    view.dropouts = Some(3);
    let expected = "\
[x] A | 4.3 ms, 1 dropout
[x] B | 4.3 ms, 3 dropouts, Kitchen is not connected
[x] C | 4.3 ms, Kitchen is not connected
[x] D | 4.3 ms, Kitchen has no output 3
    Edit Configuration…
---
3 Dropouts, Reset
";
    assert_eq!(text(&view), expected);
    assert_eq!(action(&view, "3 Dropouts, Reset"), Action::ResetCounters);
    assert_eq!(icon(&view), Icon::Running, "a lane that runs is no problem");
    view.dropouts = Some(1);
    assert_eq!(action(&view, "1 Dropout, Reset"), Action::ResetCounters);
}

#[test]
fn several_plugins() {
    let two = |bypass| PluginView { bypass, loaded: Some(Ok("EQ".into())), refused: None };
    let lanes = vec![lane("Speakers", running(0, vec![]), vec![soundid(false), two(true)])];
    let mut view = view(lanes);
    let expected = "\
[x] Speakers | 4.3 ms
    SoundID Reference…
    Bypass SoundID Reference
    EQ…
    [x] Bypass EQ
---
- No Dropouts
";
    assert_eq!(text(&view), expected);
    let edit = Edit::Bypass { lane: "Speakers".into(), slot: 1, on: false };
    assert_eq!(action(&view, "Bypass EQ"), Action::Edit(edit));

    let fails = |reason: Reason| lane("L", LaneState::Waiting(reason.clone()), vec![failed(reason)]);
    let settings = Reason::SettingsRejected {
        plugin: "EQ".into(),
        file: "L-1.plist".into(),
        detail: "error -50".into(),
    };
    view.lanes = vec![
        fails(Reason::PluginLoading),
        fails(missing_plugin()),
        fails(Reason::PluginFailed("EQ".into(), "error -50".into())),
        fails(settings),
        lane(
            "L",
            LaneState::Waiting(Reason::NotConnected("X".into())),
            vec![PluginView { bypass: false, loaded: None, refused: None }],
        ),
    ];
    view.dropouts = None;
    let expected = "\
[x] L | A plugin is loading
    - Plugin | Loading
[x] L | The plugin aufx/PSTj/SoWp is not installed. Install it and switch the lane off and on, or \
remove it from the configuration.
    Edit Configuration…
    - aufx/PSTj/SoWp | Not installed
[x] L | EQ cannot be loaded. Install it again, or remove it from the configuration.
    Edit Configuration…
    - EQ | Cannot be loaded
[x] L | EQ cannot use its saved settings. Switch the lane off and on, or remove plugins/L-1.plist.
    - EQ | Cannot use its saved settings
[x] L | Waiting for X
";
    assert_eq!(text(&view), expected);
}

#[test]
fn no_access_to_the_inputs() {
    let mut view = view(vec![lane("Speakers", LaneState::Waiting(Reason::AccessDenied), vec![])]);
    let expected = "\
[x] Speakers | No access to audio inputs. Allow it in System Settings, then open Lowline again.
    Open System Settings…
";
    assert_eq!(text(&view), expected);
    assert_eq!(action(&view, "Open System Settings…"), Action::OpenPrivacySettings);
    assert_eq!(icon(&view), Icon::Problem);
    view.lanes[0].state = LaneState::Waiting(Reason::AccessOpen);
    assert_eq!(
        text(&view),
        "[x] Speakers | Waiting for access to audio inputs. Answer the question from macOS.\n"
    );
    assert_eq!(icon(&view), Icon::Waiting);
}

/// Every reason in words for people: short enough to be read in full, and the technical cause only in
/// the tooltip.
#[test]
fn all_reasons_are_readable() {
    let (device, cause) = (|| "Scarlett 18i8 USB".to_string(), || "error -10868".to_string());
    let plugin = || "SoundID Reference".to_string();
    let settings =
        Reason::SettingsRejected { plugin: plugin(), file: "Speakers-1.plist".into(), detail: cause() };
    let reasons = [
        (Reason::NotConnected(device()), Icon::Waiting),
        (Reason::Starting, Icon::Waiting),
        (Reason::AccessOpen, Icon::Waiting),
        (Reason::PluginLoading, Icon::Waiting),
        (Reason::SameName(device()), Icon::Problem),
        (Reason::Unusable(device(), "another program uses it exclusively".into()), Icon::Problem),
        (Reason::Unusable(device(), "its sample format is not 32-bit float".into()), Icon::Problem),
        (Reason::NoInput(device(), 21), Icon::Problem),
        (Reason::NoOutput(device(), 9), Icon::Problem),
        (Reason::DeviceFailed(device(), cause()), Icon::Problem),
        (Reason::AccessDenied, Icon::Problem),
        (missing_plugin(), Icon::Problem),
        (Reason::PluginFailed(plugin(), cause()), Icon::Problem),
        (Reason::PluginRefuses(plugin(), cause()), Icon::Problem),
        (settings, Icon::Problem),
        (Reason::Failed(cause()), Icon::Problem),
    ];
    for (reason, expected) in reasons {
        let has_cause = format!("{reason:?}").contains("error");
        let view = view(vec![lane("Speakers", LaneState::Waiting(reason), vec![])]);
        let item = &items(&view)[0];
        println!("{}", item.subtitle);
        assert_eq!(icon(&view), expected, "{}", item.subtitle);
        assert!(!item.subtitle.contains("error") && !item.subtitle.contains('…'), "{}", item.subtitle);
        assert_eq!(item.tooltip.contains("(error -10868)"), has_cause);
        // What needs somebody to act says how, in a sentence of its own.
        assert_eq!(
            item.subtitle.ends_with('.'),
            !matches!(
                item.subtitle.as_str(),
                "Starting" | "A plugin is loading" | "Waiting for Scarlett 18i8 USB"
            )
        );
    }
}

#[test]
fn problems_come_first() {
    let mut view = view(vec![lane("Speakers", LaneState::Off, vec![])]);
    view.config_error = Some(Problem::new("config.toml, line 12", "there is no [device.scarlet]", ""));
    view.problems = vec![Problem::new("The change is not saved", "It ends with the program.", "error 13")];
    view.paused = true;
    let expected = "\
(!) config.toml, line 12 | there is no [device.scarlet]. Click to edit.
- (!) The change is not saved | It ends with the program.
- (!) Switched off after several crashes | Click a lane to switch it on.
---
Speakers | Off
";
    assert_eq!(text(&view), expected);
    assert_eq!(action(&view, "config.toml, line 12"), Action::OpenConfig);
    let tooltips: Vec<String> = items(&view).into_iter().take(3).map(|item| item.tooltip).collect();
    assert_eq!(tooltips, ["", "It ends with the program. (error 13)", ""]);

    // A long message keeps the hint, and is complete in the tooltip.
    let long = "unknown key, expected one of: ".to_string() + &"something, ".repeat(20);
    view.config_error = Some(Problem::new("config.toml, line 1", long.clone(), ""));
    let item = &items(&view)[0];
    assert!(item.subtitle.ends_with("something…. Click to edit."), "{}", item.subtitle);
    assert!(item.subtitle.chars().count() <= 140);
    assert_eq!(item.tooltip, long);
}

#[test]
fn each_problem_shows_in_the_icon() {
    let calm = view(vec![lane("Speakers", running(0, vec![]), vec![])]);
    let problem = || Problem::new("", "", "");
    let broken = View { config_error: Some(problem()), ..calm.clone() };
    let failed = View { problems: vec![problem()], ..calm.clone() };
    let paused = View { paused: true, ..calm.clone() };
    assert!([broken, failed, paused].iter().all(|view| icon(view) == Icon::Problem));
    // Of several lanes, the one in trouble counts.
    let mut mixed = calm;
    mixed.lanes.push(lane("Off", LaneState::Off, vec![]));
    assert_eq!(icon(&mixed), Icon::Running);
    mixed.lanes.push(lane("B", LaneState::Waiting(Reason::NotConnected("X".into())), vec![]));
    assert_eq!(icon(&mixed), Icon::Waiting);
    mixed.lanes.push(lane("C", LaneState::Waiting(missing_plugin()), vec![]));
    assert_eq!(icon(&mixed), Icon::Problem);
}

#[test]
fn an_empty_configuration() {
    let mut view = View::default();
    assert_eq!(text(&view), "No lanes yet. Edit Configuration…\n");
    assert_eq!(action(&view, "No lanes yet. Edit Configuration…"), Action::OpenConfig);
    assert_eq!(icon(&view), Icon::Off);
    // With a broken file nobody knows whether there are any.
    view.config_error = Some(Problem::new("config.toml", "The file cannot be read", "denied"));
    assert_eq!(text(&view), "(!) config.toml | The file cannot be read. Click to edit.\n");
    assert_eq!(items(&view)[0].tooltip, "The file cannot be read (denied)");
}

#[test]
fn devices() {
    let sizes = |info: DeviceInfo| {
        let view = View { devices: vec![device(Ok(info))], ..View::default() };
        text(&view).split_once("Buffer Size\n").unwrap().1.to_string()
    };
    // An unusual buffer is listed, and only what the device can do.
    let coarse = DeviceInfo { buffer: 48, buffer_range: (32, 100), ..scarlett() };
    assert_eq!(sizes(coarse), "    32 frames (5.0 ms)\n    [x] 48 frames (5.7 ms)\n    64 frames (6.3 ms)\n");
    // Only outputs: one buffer instead of two.
    let speakers = DeviceInfo { inputs: 0, buffer_range: (16, 16), ..scarlett() };
    assert_eq!(sizes(speakers), "    [x] 16 frames (1.9 ms)\n");

    let missing = device(Err(Reason::NotConnected("Scarlett".into())));
    let twin = device(Err(Reason::SameName("Scarlett".into())));
    let cd = device(Ok(DeviceInfo { rate: 44_100.0, ..scarlett() }));
    let view = View { devices: vec![missing, twin, cd], ..View::default() };
    let text = text(&view);
    assert!(text.contains("- Scarlett | Not connected\n"));
    assert!(text.contains("- Scarlett | Several devices are called Scarlett. Add the uid"));
    assert!(text.contains("| 44.1 kHz, 16 frames >"));
    assert!(!text.contains("secret"));
}

#[test]
fn long_texts_stay_narrow() {
    let name = "A lane with a name that goes on and on and does not come to an end";
    let missing = (1..9).map(|i| Reason::NotConnected(format!("Loudspeaker number {i}"))).collect();
    let view = view(vec![lane(name, running(2, missing), vec![soundid(false)])]);
    let item = &items(&view)[0];
    assert_eq!(item.title, "A lane with a name that goes on and on and does…");
    assert!(item.subtitle.starts_with("4.3 ms, 2 dropouts, Loudspeaker number 1 is not connected"));
    assert!(item.subtitle.ends_with('…') && item.subtitle.chars().count() <= 140);
    assert!(
        item.tooltip.starts_with(name) && item.tooltip.ends_with("Loudspeaker number 8 is not connected")
    );
    // The action has the whole name.
    let edit = Edit::Enabled { lane: name.into(), on: false };
    assert_eq!(item.action, Some(Action::Edit(edit)));
}

#[test]
fn one_line_for_older_systems() {
    let view = view(vec![
        lane("Speakers", running(0, vec![]), vec![]),
        lane("Phones", LaneState::Waiting(missing_plugin()), vec![]),
    ]);
    let items: Vec<Item> = items(&view).into_iter().map(Item::flat).collect();
    assert_eq!((items[0].title.as_str(), items[0].subtitle.as_str()), ("Speakers – 4.3 ms", ""));
    assert_eq!(items[1].title, "Phones – The plugin aufx/PSTj/SoWp is not installed. Install it…");
    assert!(items[1].tooltip.ends_with("or remove it from the configuration."));
    assert_eq!(items.last().unwrap().title, "Quit Lowline");
}
