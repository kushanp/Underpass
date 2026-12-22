use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=../../res/Underpass.ico");
    let target = env::var("TARGET").unwrap();
    if !target.ends_with("-windows-msvc") {
        return;
    }

    println!("cargo:rustc-link-arg-bin=underpass=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    let compiler = find_msvc_tools::find_windows_sdk(env::consts::ARCH)
        .and_then(|sdk| sdk.path().map(|dir| dir.join("rc.exe")).find(|p| p.is_file()))
        .unwrap_or_else(|| PathBuf::from("rc.exe"));
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let resource = out.join("app.res");
    // underpass-version's build script passes the version on through `links`.
    let version = env::var("DEP_UNDERPASS_VERSION_VERSION").expect("underpass-version sets the version");
    let script = out.join("app.rc");
    let text = fs::read_to_string("app.rc")
        .unwrap()
        .replace("@VERSION_COMMAS@", &version.replace('.', ","))
        .replace("@VERSION@", &version);
    fs::write(&script, text).unwrap();
    let status = Command::new(compiler)
        .args(["/nologo", "/fo"])
        .arg(&resource)
        .arg(&script)
        .status()
        .expect("failed to run the Windows SDK resource compiler");
    assert!(status.success(), "failed to compile the application resources");
    println!("cargo:rustc-link-arg-bin=underpass={}", resource.display());
}
