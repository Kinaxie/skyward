use std::process::Command;

const HASH: &str = "d1f8d9c8474bb6c7bd0a07a8e8bdb206d556b16db1bd4937621b13488738af7e";

#[test]
fn stock_reports_the_partition_to_take_from_the_ota() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("device.toml");
    let base = "[device]\ncodename = \"test\"\n[stock]\nversion = \"OS4\"\npackage = \"https://example.com/OS4.zip\"\n";
    for (partition, config_fields) in [
        ("recovery", format!("recovery = \"{HASH}\"\n")),
        ("vendor_boot", format!("partition = \"vendor_boot\"\nsha256 = \"{HASH}\"\n")),
    ] {
        std::fs::write(&config, format!("{base}{config_fields}")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_skyward-pack"))
            .arg("stock")
            .arg("--config")
            .arg(&config)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let fields = String::from_utf8(output.stdout).unwrap();
        assert!(fields.lines().any(|line| line == format!("partition={partition}")), "{fields}");
        assert!(fields.lines().any(|line| line == format!("sha256={HASH}")), "{fields}");
        let legacy = format!("recovery={HASH}");
        assert_eq!(fields.lines().find(|line| line.starts_with("recovery=")),
            (partition == "recovery").then_some(legacy.as_str()));
    }
}

#[test]
fn only_vendor_boot_requires_opt_in_and_the_configured_stock_digest_when_packing_locally() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("device.toml");
    let stock = dir.path().join("stock.img");
    std::fs::write(&stock, include_bytes!("avb-footer-4096.bin")).unwrap();
    let base = "[device]\ncodename = \"test\"\n[stock]\nversion = \"OS4\"\npackage = \"https://example.com/OS4.zip\"\n";
    let out = dir.path().join("out.img");
    for (partition, opt_in, expected_error) in [
        ("recovery", false, "header"),
        ("recovery", true, "header"),
        ("vendor_boot", false, "vendor_boot builds require --experimental-vendor-boot"),
        ("vendor_boot", true, "not the configured stock vendor_boot image"),
    ] {
        std::fs::write(&config, format!("{base}partition = \"{partition}\"\nsha256 = \"{HASH}\"\n")).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_skyward-pack"));
        cmd.args(["recovery", "--stock"]).arg(&stock)
            .arg("--config").arg(&config)
            .args(["--binary", "unused", "--system-init", "unused", "--icu", "unused", "--font", "unused", "--mono", "unused", "--mono-license", "unused", "--out"]).arg(&out);
        if opt_in {
            cmd.arg("--experimental-vendor-boot");
        }
        let output = cmd.output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(error.contains(expected_error), "{partition} opt_in={opt_in}: {error}");
        assert!(!out.exists());
    }
}
