use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=c/layer_shell.c");
    println!("cargo:rerun-if-changed=c/wlr-layer-shell-unstable-v1.xml");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let xml = PathBuf::from("c/wlr-layer-shell-unstable-v1.xml");
    let xdg_xml = PathBuf::from("/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml");
    let header = out_dir.join("wlr-layer-shell-unstable-v1-client-protocol.h");
    let proto_c = out_dir.join("wlr-layer-shell-unstable-v1-protocol.c");
    let xdg_c = out_dir.join("xdg-shell-protocol.c");

    let st1 = Command::new("wayland-scanner")
        .arg("client-header")
        .arg(&xml)
        .arg(&header)
        .status()
        .expect("wayland-scanner client-header");
    assert!(st1.success(), "wayland-scanner client-header failed");

    let st2 = Command::new("wayland-scanner")
        .arg("private-code")
        .arg(&xml)
        .arg(&proto_c)
        .status()
        .expect("wayland-scanner private-code");
    assert!(st2.success(), "wayland-scanner private-code failed");

    let st3 = Command::new("wayland-scanner")
        .arg("private-code")
        .arg(&xdg_xml)
        .arg(&xdg_c)
        .status()
        .expect("wayland-scanner xdg-shell");
    assert!(st3.success(), "wayland-scanner xdg-shell failed");

    let pkg_out = Command::new("pkg-config")
        .args(["--cflags", "gtk+-3.0", "wayland-client"])
        .output()
        .expect("pkg-config --cflags gtk+-3.0 wayland-client");
    assert!(pkg_out.status.success(), "pkg-config failed");
    let cflags_str = String::from_utf8_lossy(&pkg_out.stdout);
    let cflags: Vec<&str> = cflags_str.split_whitespace().collect();

    let proto_o = out_dir.join("wlr-layer-shell-protocol.o");
    let xdg_o = out_dir.join("xdg-shell-protocol.o");
    let shim_o = out_dir.join("layer_shell.o");
    let lib_a = out_dir.join("libvikram_layer_shell.a");

    for (src, obj) in [(&proto_c, &proto_o), (&xdg_c, &xdg_o)] {
        let st = Command::new("cc")
            .args(["-O2", "-fPIC", "-c"])
            .args(&cflags)
            .arg(src)
            .arg("-o")
            .arg(obj)
            .status()
            .expect("cc proto");
        assert!(st.success(), "cc proto failed");
    }

    let cc_shim = Command::new("cc")
        .args(["-O2", "-fPIC", "-c"])
        .args(&cflags)
        .arg(format!("-I{}", out_dir.display()))
        .arg("c/layer_shell.c")
        .arg("-o")
        .arg(&shim_o)
        .status()
        .expect("cc layer_shell.c");
    assert!(cc_shim.success(), "cc layer_shell.c failed");

    let ar_st = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_a)
        .arg(&proto_o)
        .arg(&xdg_o)
        .arg(&shim_o)
        .status()
        .expect("ar rcs");
    assert!(ar_st.success(), "ar failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=vikram_layer_shell");
    println!("cargo:rustc-link-lib=wayland-client");
}
