fn main() {
    println!("cargo:rerun-if-changed=src/libmtp_bridge.c");
    if std::env::var("CARGO_CFG_TARGET_FAMILY").as_deref() == Ok("unix") {
        println!("cargo:rerun-if-env-changed=NYATERM_MTP_DEPS_DIR");
        let prefix = std::env::var_os("NYATERM_MTP_DEPS_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mtp-deps")
            })
            .join(std::env::var("TARGET").unwrap());
        if prefix.join("lib/pkgconfig").exists() {
            // Build scripts are single threaded; this changes only this build-script process.
            unsafe {
                std::env::set_var("PKG_CONFIG_PATH", prefix.join("lib/pkgconfig"));
            }
            println!(
                "cargo:rustc-link-arg=-Wl,-rpath,{}",
                prefix.join("lib").display()
            );
        }
        let mtp = pkg_config::Config::new()
            .cargo_metadata(false)
            .atleast_version("1.1.19")
            .probe("libmtp")
            .expect("install libmtp and libusb development packages");
        let mut build = cc::Build::new();
        for path in mtp.include_paths {
            build.include(path);
        }
        build
            .file("src/libmtp_bridge.c")
            .warnings(true)
            .compile("nyaterm_mtp_bridge");
        // Emit libmtp after its callers in the bridge archive so --as-needed
        // linkers keep the shared library when resolving the bridge symbols.
        pkg_config::Config::new()
            .atleast_version("1.1.19")
            .probe("libmtp")
            .expect("install libmtp and libusb development packages");
    }
}
