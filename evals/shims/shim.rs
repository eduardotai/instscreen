// Copied to cargo.exe, gh.exe and ssh.exe. A real .exe receives arguments from PowerShell with the
// same quoting damage the real tools get; a .cmd would not. Forwards everything to shim.mjs.
fn main() {
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_owned();
    let status = std::process::Command::new(std::env::var("EVAL_NODE").unwrap())
        .arg(std::env::var("EVAL_SHIM").unwrap())
        .arg(name)
        .args(std::env::args_os().skip(1))
        .status()
        .unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
