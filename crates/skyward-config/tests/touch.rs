use skyward_config::DeviceConfig;

#[test]
fn a_named_panel_excludes_other_direct_inputs_and_unnamed_panels() {
    let device = "[device]\ncodename = 'fixture'\n";
    let named = DeviceConfig::parse(&format!("{device}[touch]\nname = 'Front'")).unwrap().touch;
    assert!(named.matches_panel(Some("Front")));
    assert!(!named.matches_panel(Some("Front pen")));
    assert!(!named.matches_panel(None));
    let automatic = DeviceConfig::parse(device).unwrap().touch;
    assert!(automatic.matches_panel(None));
    assert!(automatic.matches_panel(Some("Front pen")));
}

#[test]
fn venice_pairs_raw_input_with_the_stock_front_panel_service() {
    let cfg = DeviceConfig::parse(include_str!("../../../devices/venice.toml")).unwrap();
    assert_eq!(cfg.touch.name.as_deref(), Some("Xiaomi_Touch_Input_0"));
    assert!(cfg.touch.writes.iter().any(|w| w.path == "/sys/class/touch/touch_dev/enable_touch_raw" && w.value == "1"));
    let host = cfg.services.iter().find(|s| s.path == "/odm/bin/touch_report_debug").expect("stock touch processing");
    assert!(host.args.is_empty(), "the default entry selects panel 0; subcommands are diagnostics");
    assert!(!host.oneshot, "the UI does not wait for a touch daemon to exit");
    assert_eq!(host.user.as_deref(), Some("system"));
    assert!(host.libraries.iter().any(|dir| dir == "/odm/lib64"));
}
