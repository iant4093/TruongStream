use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=Transport/WpdPtpTransport.cpp");
    println!("cargo:rerun-if-changed=VideoPipeline/D3D11VideoPipeline.cpp");
    println!("cargo:rerun-if-changed=VideoPipeline/MfHdmiCapture.cpp");
    println!("cargo:rerun-if-changed=VideoPipeline/LutPipeline.hlsl");
    println!("cargo:rerun-if-changed=VirtualCamSink/MfVirtualCamSink.cpp");
    println!("cargo:rerun-if-changed=VirtualCamSource/TsVirtualCamSource.cpp");
    println!("cargo:rerun-if-changed=VirtualCamSource/TsVirtualCamSource.def");
    println!("cargo:rerun-if-changed=VirtualCamSource/TsVcamProtocol.h");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .define("NOMINMAX", None)
        .file("Transport/WpdPtpTransport.cpp")
        .file("VideoPipeline/D3D11VideoPipeline.cpp")
        .file("VideoPipeline/MfHdmiCapture.cpp")
        .file("VirtualCamSink/MfVirtualCamSink.cpp")
        .warnings(false)
        .compile("truongstream_windows_native");

    for lib in [
        "d3d11",
        "dxgi",
        "d3dcompiler",
        "mf",
        "mfplat",
        "mfreadwrite",
        "mfuuid",
        "ole32",
        "oleaut32",
        "uuid",
        "propsys",
        "portabledeviceguids",
        "user32",
        "shell32",
        "advapi32",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dll = out_dir.join("truongstream_vcam.dll");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        build_virtual_camera_dll(&out_dir, &dll);
    } else {
        // Only MSVC builds ship; other toolchains embed an empty file and report the virtual
        // camera as unavailable.
        fs::write(&dll, []).expect("write placeholder virtual camera DLL");
    }
}

/// The virtual camera media source is a separate DLL that Windows loads into its camera
/// service. It's linked here and embedded in the app, which installs it on first use. The C
/// runtime is linked statically so the camera service needs nothing else installed.
fn build_virtual_camera_dll(out_dir: &Path, dll: &Path) {
    let objects = cc::Build::new()
        .cpp(true)
        .std("c++17")
        .define("NOMINMAX", None)
        .static_crt(true)
        .file("VirtualCamSource/TsVirtualCamSource.cpp")
        .out_dir(out_dir.join("vcam_source"))
        .warnings(false)
        .compile_intermediates();

    let target = env::var("TARGET").expect("TARGET");
    let machine = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "ARM64",
        Ok("x86") => "X86",
        _ => "X64",
    };
    let linker = cc::windows_registry::find_tool(&target, "link.exe")
        .expect("link.exe is needed to build the virtual camera DLL");
    let status = linker
        .to_command()
        .arg("/NOLOGO")
        .arg("/DLL")
        .arg(format!("/MACHINE:{machine}"))
        .arg(format!("/OUT:{}", dll.display()))
        .arg(format!(
            "/DEF:{}",
            PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
                .join("VirtualCamSource")
                .join("TsVirtualCamSource.def")
                .display()
        ))
        .args(&objects)
        .args([
            "mfplat.lib",
            "mfuuid.lib",
            "ole32.lib",
            "advapi32.lib",
            "kernel32.lib",
            "user32.lib",
        ])
        .status()
        .expect("run link.exe for the virtual camera DLL");
    assert!(status.success(), "linking the virtual camera DLL failed");
}
