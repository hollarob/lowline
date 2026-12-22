//! What runs when devices come, go and change. The control side is played by `World`.

use lowline::core::config::Config;
use lowline::core::plan::*;

const CONFIG: &str = r#"
[device.main]
uid = "main-uid"
name = "Interface"
buffer = 16
[device.extra]
name = "Speakers"

[[lane]]
name = "A"
inputs = ["main:1", "main:2"]
outputs = ["main:3", "main:4", { to = "extra:1", from = 1 }]
[[lane]]
name = "B"
inputs = ["main:1"]
outputs = ["main:5"]
"#;

fn device(object: u32, uid: &str, name: &str) -> DeviceInfo {
    DeviceInfo {
        object,
        uid: uid.into(),
        name: name.into(),
        inputs: 20,
        outputs: 8,
        rate: 48_000.0,
        buffer: 16,
        buffer_range: (15, 4096),
        rates: vec![44_100.0, 48_000.0, 96_000.0],
        input_latency: 100,
        output_latency: 76,
        problem: None,
    }
}

fn main_device(object: u32) -> DeviceInfo {
    device(object, "main-uid", "Interface")
}

fn extra_device(object: u32) -> DeviceInfo {
    DeviceInfo { inputs: 0, outputs: 2, ..device(object, "extra-uid", "Speakers") }
}

/// Carries out changes as the engine does and checks that they make sense.
#[derive(Default)]
struct World {
    devices: Vec<DeviceSpec>,
    lanes: Vec<(String, LaneSpec)>,
}

impl World {
    fn reconcile(&mut self, config: &str, devices: &[DeviceInfo]) -> (Plan, Changes) {
        let plan = plan(&Config::parse(config).unwrap(), devices, false, |_, _| Ok(()));
        let changes = changes(&self.devices, &self.lanes, &plan);
        for name in &changes.stop_lanes {
            let index = self.lanes.iter().position(|l| l.0 == *name).expect("stops a running lane");
            self.lanes.remove(index);
        }
        for uid in &changes.stop_devices {
            assert!(!self.lanes.iter().any(|l| l.1.uses(uid)), "a lane still uses {uid}");
            self.devices.retain(|d| d.uid != *uid);
        }
        for device in &changes.start_devices {
            assert!(!self.devices.iter().any(|d| d.uid == device.uid), "started twice");
            self.devices.push(device.clone());
        }
        for (name, spec) in &changes.start_lanes {
            assert!(self.devices.iter().any(|d| d.uid == spec.clock));
            assert!(!self.lanes.iter().any(|l| l.0 == *name), "started twice");
            self.lanes.push((name.clone(), spec.clone()));
        }
        let again = lowline::core::plan::changes(&self.devices, &self.lanes, &plan);
        assert_eq!(again, Changes::default(), "not settled");
        (plan, changes)
    }

    fn running(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.lanes.iter().map(|l| l.0.as_str()).collect();
        names.sort_unstable();
        names
    }
}

fn wanted<'p>(plan: &'p Plan, lane: &str) -> &'p Wanted {
    &plan.lanes.iter().find(|l| l.0 == lane).unwrap().1
}

#[test]
fn a_missing_device_is_waited_for() {
    let mut world = World::default();
    let (plan, changes) = world.reconcile(CONFIG, &[extra_device(9)]);
    assert_eq!(changes, Changes::default(), "nothing is opened");
    assert_eq!(*wanted(&plan, "A"), Wanted::Waiting(Reason::NotConnected("Interface".into())));

    let (plan, _) = world.reconcile(CONFIG, &[main_device(1)]);
    assert_eq!(world.running(), ["A", "B"]);
    let Wanted::Run(spec, missing) = wanted(&plan, "A") else { panic!() };
    assert_eq!(*missing, [Reason::NotConnected("Speakers".into())]);
    assert!(spec.remote_outputs.is_empty() && spec.local_outputs.len() == 2);

    // The second output device appears: only the lane that uses it changes.
    let (_, changes) = world.reconcile(CONFIG, &[main_device(1), extra_device(9)]);
    assert_eq!(changes.stop_lanes, ["A"]);
    assert!(changes.stop_devices.is_empty());
    assert_eq!(world.lanes.iter().find(|l| l.0 == "A").unwrap().1.remote_outputs.len(), 1);

    // It goes again: the lane goes on with the other outputs.
    let (_, changes) = world.reconcile(CONFIG, &[main_device(1)]);
    assert_eq!((changes.stop_lanes, changes.stop_devices), (vec!["A".into()], vec!["extra-uid".into()]));
    assert_eq!(world.running(), ["A", "B"]);
}

#[test]
fn a_device_disappears_and_returns() {
    let mut world = World::default();
    world.reconcile(CONFIG, &[main_device(1)]);
    let (_, changes) = world.reconcile(CONFIG, &[]);
    assert_eq!(changes.stop_lanes, ["A", "B"]);
    assert!(world.lanes.is_empty() && world.devices.is_empty());
    world.reconcile(CONFIG, &[main_device(2)]);
    assert_eq!(world.running(), ["A", "B"]);
    // Gone and back within the settling time: the same UID, but a new object.
    let (_, changes) = world.reconcile(CONFIG, &[main_device(3)]);
    assert_eq!((changes.stop_devices.len(), changes.start_devices.len()), (1, 1));
    assert_eq!(changes.start_lanes.len(), 2);
}

#[test]
fn changed_settings_rebuild_the_lanes() {
    let mut world = World::default();
    world.reconcile(CONFIG, &[main_device(1), extra_device(9)]);
    let rate = DeviceInfo { rate: 96_000.0, ..main_device(1) };
    let buffer = DeviceInfo { buffer: 64, ..main_device(1) };
    let fewer_inputs = DeviceInfo { inputs: 12, ..main_device(1) };
    for changed in [rate, buffer, fewer_inputs] {
        let (_, changes) = world.reconcile(CONFIG, &[changed.clone(), extra_device(9)]);
        assert_eq!(changes.start_devices.len(), 1, "the other device goes on");
        assert_eq!(changes.start_devices[0].rate, changed.rate);
        assert_eq!(world.running(), ["A", "B"]);
    }
    // Another rate on the second device only concerns the lane that uses it.
    let main = DeviceInfo { inputs: 12, ..main_device(1) };
    let extra = DeviceInfo { rate: 44_100.0, ..extra_device(9) };
    let (_, changes) = world.reconcile(CONFIG, &[main, extra]);
    assert_eq!(changes.stop_lanes, ["A"]);
    // Channels that no longer exist.
    let small = DeviceInfo { outputs: 4, ..main_device(1) };
    let (plan, _) = world.reconcile(CONFIG, &[small, extra_device(9)]);
    assert_eq!(*wanted(&plan, "B"), Wanted::Waiting(Reason::NoOutput("Interface".into(), 5)));
    assert_eq!(world.running(), ["A"]);
}

#[test]
fn switching_a_lane_leaves_the_others_alone() {
    let mut world = World::default();
    let one = CONFIG.replace("name = \"B\"", "name = \"B\"\nenabled = false");
    let (plan, _) = world.reconcile(&one, &[main_device(1)]);
    assert_eq!(*wanted(&plan, "B"), Wanted::Off);
    let (_, changes) = world.reconcile(CONFIG, &[main_device(1)]);
    assert!(changes.stop_lanes.is_empty() && changes.stop_devices.is_empty());
    assert!(changes.start_devices.is_empty());
    assert_eq!(changes.start_lanes.len(), 1);
    let (_, changes) = world.reconcile(&one, &[main_device(1)]);
    assert_eq!(changes.stop_lanes, ["B"]);
    // The last lane goes: the device is closed.
    let none = one.replace("name = \"A\"", "name = \"A\"\nenabled = false");
    let (_, changes) = world.reconcile(&none, &[main_device(1)]);
    assert_eq!(changes.stop_devices, ["main-uid"]);
}

#[test]
fn a_reload_touches_only_what_changed() {
    let lane = |name: &str, rest: &str| format!("[[lane]]\nname = \"{name}\"\n{rest}\n");
    let plugin = |id: &str| format!("[[lane.plugin]]\nid = \"aufx/{id}/Manu\"\n");
    let devices = "[device.main]\nuid = \"main-uid\"\n[device.extra]\nuid = \"extra-uid\"\n\
                   [device.third]\nuid = \"third-uid\"\n";
    let keep = lane("Keep", "inputs = [\"main:1\"]\noutputs = [\"main:1\", { to = \"third:1\", from = 1 }]");
    let chain = lane("Chain", "inputs = [\"main:2\"]\noutputs = [\"main:3\"]") + &plugin("abcd");
    let moved = lane("Move", "inputs = [\"main:2\"]\noutputs = [\"extra:1\"]");
    // It shares its channels, so that the main device stays as it is without it.
    let gone = lane("Gone", "inputs = [\"main:1\"]\noutputs = [\"main:3\"]");
    let old = lane("Old", "inputs = [\"main:1\"]\noutputs = [\"main:4\"]");
    let before = [devices, &keep, &chain, &moved, &gone, &old].concat();
    let after = [
        devices,
        &keep,
        &(chain.clone() + &plugin("efgh")),
        &moved.replace("extra:1", "extra:2"),
        &old.replace("Old", "New"),
    ]
    .concat();
    let third = DeviceInfo { inputs: 0, outputs: 2, ..device(5, "third-uid", "Monitor") };
    let present = [main_device(1), extra_device(9), third];

    let mut world = World::default();
    world.reconcile(&before, &present);
    assert_eq!(world.running(), ["Chain", "Gone", "Keep", "Move", "Old"]);
    let (_, changes) = world.reconcile(&after, &present);
    assert_eq!(changes.stop_lanes, ["Chain", "Move", "Gone", "Old"]);
    let started: Vec<&str> = changes.start_lanes.iter().map(|l| l.0.as_str()).collect();
    assert_eq!(started, ["Chain", "Move", "New"]);
    // Only the second device uses another channel now.
    assert_eq!(changes.stop_devices, ["extra-uid"]);
    let opened: Vec<&str> = changes.start_devices.iter().map(|d| d.uid.as_str()).collect();
    assert_eq!(opened, ["extra-uid"]);
    assert_eq!(world.running(), ["Chain", "Keep", "Move", "New"]);
    // The same file once more changes nothing.
    let (_, changes) = world.reconcile(&after, &present);
    assert_eq!(changes, Changes::default());
}

#[test]
fn a_change_of_bypass_or_name_only() {
    let mut world = World::default();
    let with_plugin = CONFIG.replace(
        "outputs = [\"main:5\"]",
        "outputs = [\"main:5\"]\n[[lane.plugin]]\nid = \"aufx/abcd/Manu\"",
    );
    world.reconcile(&with_plugin, &[main_device(1)]);
    // Bypass is a switch in the running lane.
    let (_, changes) = world.reconcile(&format!("{with_plugin}bypass = true"), &[main_device(1)]);
    assert_eq!(changes, Changes::default());
}

#[test]
fn devices_are_found_by_uid_then_by_unique_name() {
    let config = Config::parse(CONFIG).unwrap();
    let main = &config.devices[0];
    // Another USB port gives some devices another UID.
    let moved = device(1, "other-uid", "Interface");
    assert_eq!(find(main, std::slice::from_ref(&moved)).unwrap().object, 1);
    assert_eq!(find(main, &[moved.clone(), main_device(2)]).unwrap().object, 2);
    let twin = device(3, "third-uid", "Interface");
    let twins = [moved, twin];
    assert!(find(main, &twins).is_none(), "ambiguous");
    assert_eq!(resolve(main, &twins), Err(Reason::SameName("Interface".into())));
}

#[test]
fn an_unusable_device_and_a_crash_pause() {
    let config = Config::parse(CONFIG).unwrap();
    let broken = DeviceInfo { problem: Some("no float format".into()), ..main_device(1) };
    let result = plan(&config, &[broken], false, |_, _| Ok(()));
    let reason = Reason::Unusable("Interface".into(), "no float format".into());
    assert_eq!(*wanted(&result, "A"), Wanted::Waiting(reason));
    let result = plan(&config, &[main_device(1)], true, |_, _| Ok(()));
    assert_eq!(*wanted(&result, "A"), Wanted::Off);
    assert!(result.devices.is_empty());
}

#[test]
fn settings_are_tried_once_and_only_where_needed() {
    let config = Config::parse(CONFIG).unwrap();
    let main = DeviceInfo { buffer: 512, ..main_device(1) };
    let tried = |setting: Setting| Tried { object: 1, setting, rate: main_device(1).rate };
    let wanted = settings(&config, &[main.clone(), extra_device(9)], &[]);
    assert_eq!(wanted, [tried(Setting::Buffer(16))]);
    // Refused: the device stays as it is. Connected again: another try.
    assert!(settings(&config, std::slice::from_ref(&main), &wanted).is_empty());
    assert_eq!(settings(&config, &[DeviceInfo { object: 2, ..main.clone() }], &wanted).len(), 1);
    // Another rate: macOS has changed the buffer too, so it is set again. A rate is asked for once.
    let faster = [DeviceInfo { rate: 96_000.0, ..main.clone() }];
    assert!(wanted[0].counts(std::slice::from_ref(&main)) && !wanted[0].counts(&faster));
    assert!(tried(Setting::Rate(48_000.0)).counts(&faster) && !wanted[0].counts(&[]));
    // Raised to what the device can do.
    let coarse = DeviceInfo { buffer_range: (32, 512), ..main.clone() };
    assert_eq!(settings(&config, &[coarse], &[]), [tried(Setting::Buffer(32))]);
    // A driver that reports nonsense must not end the program.
    let twisted = DeviceInfo { buffer_range: (64, 32), ..main.clone() };
    assert_eq!(settings(&config, &[twisted], &[]), [tried(Setting::Buffer(64))]);
    let nothing = DeviceInfo { buffer_range: (0, 0), ..main.clone() };
    assert_eq!(settings(&config, &[nothing], &[]), [tried(Setting::Buffer(1))]);
    // Nothing is touched while all lanes are off.
    let mut off = config.clone();
    off.lanes.iter_mut().for_each(|l| l.enabled = false);
    assert!(settings(&off, std::slice::from_ref(&main), &[]).is_empty());
    // A sample rate only if the device has it.
    let rate = |rate: &str| CONFIG.replace("buffer = 16", &format!("sample_rate = {rate}"));
    let config = Config::parse(&rate("96000")).unwrap();
    assert_eq!(settings(&config, std::slice::from_ref(&main), &[]), [tried(Setting::Rate(96_000.0))]);
    let config = Config::parse(&rate("88200")).unwrap();
    assert!(settings(&config, &[main], &[]).is_empty());
}

#[test]
fn latency_of_the_fast_path_and_across_devices() {
    let config = Config::parse(CONFIG).unwrap();
    let devices = [main_device(1), extra_device(9)];
    let result = plan(&config, &devices, false, |_, _| Ok(()));
    let Wanted::Run(spec, _) = wanted(&result, "B") else { panic!() };
    let latency = lowline::core::build::latency(spec, &devices).unwrap();
    assert!((latency - (176.0 + 32.0) / 48_000.0).abs() < 1e-9);
}

#[test]
fn a_lane_that_is_not_ready_opens_no_device() {
    let config = Config::parse(CONFIG).unwrap();
    let ready = |lane: &str, _: &LaneSpec| if lane == "A" { Err("loading".into()) } else { Ok(()) };
    let result = plan(&config, &[main_device(1), extra_device(9)], false, ready);
    assert_eq!(*wanted(&result, "A"), Wanted::Waiting("loading".into()));
    let devices: Vec<&str> = result.devices.iter().map(|d| d.uid.as_str()).collect();
    assert_eq!(devices, ["main-uid"], "only what lane B uses");
}
