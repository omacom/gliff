fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/pw.c");

    let pw = pkg_config::Config::new()
        .atleast_version("0.3")
        .probe("libpipewire-0.3")
        .expect("libpipewire-0.3 development files (pkg-config libpipewire-0.3)");
    let opus = pkg_config::Config::new()
        .probe("opus")
        .expect("opus development files (pkg-config opus)");

    let mut build = cc::Build::new();
    build.file("src/pw.c");
    build.warnings(true);
    build.extra_warnings(true);
    for inc in pw.include_paths.iter().chain(opus.include_paths.iter()) {
        build.include(inc);
    }
    build.compile("gliff_pw_shim");

    // Re-emit link flags after the static shim so GNU ld resolves symbols
    // referenced by libgliff_pw_shim.a in libpipewire-0.3 and libopus.
    for lib in &pw.libs {
        println!("cargo:rustc-link-lib={lib}");
    }
    for lib in &opus.libs {
        println!("cargo:rustc-link-lib={lib}");
    }
}
