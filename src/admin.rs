//! "Always run as administrator": a Task Scheduler entry without any trigger starts this exe with full
//! rights, so Windows asks once (when the entry is made) instead of at every start.
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::remote::config::RemoteConfig;
use crate::NO_WIN;

fn task_name() -> String {
    let user: String = std::env::var("USERNAME").unwrap_or_default().chars().filter(|c| !r#"\/:*?"<>|"#.contains(*c)).collect();
    format!("QR Share Admin {}", user).trim_end().to_string()
}

fn schtasks(args: &[&str]) -> bool {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    Command::new(Path::new(&root).join("System32").join("schtasks.exe"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(NO_WIN)
        .status()
        .is_ok_and(|s| s.success())
}

fn this_exe() -> Option<String> {
    std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned())
}

/// The defaults of `schtasks /create` would end the app after 3 days, refuse to start on battery and run
/// it below normal priority, hence the full definition.
fn task_xml(user: &str, exe: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts QR Share with administrator rights. Turn it off in the settings of QR Share.</Description></RegistrationInfo>
  <Triggers />
  <Principals><Principal id="Author"><UserId>{}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>Parallel</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{}</Command></Exec></Actions>
</Task>"#,
        esc(user),
        esc(exe)
    )
}

fn create_task(exe: &str) -> bool {
    let var = |n| std::env::var(n).unwrap_or_default();
    let xml = task_xml(&format!("{}\\{}", var("USERDOMAIN"), var("USERNAME")), exe);
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    let file = crate::data_dir().join(format!("task-{}.xml", std::process::id()));
    if std::fs::write(&file, bytes).is_err() {
        return false;
    }
    let ok = schtasks(&["/create", "/f", "/tn", &task_name(), "/xml", &file.to_string_lossy()]);
    let _ = std::fs::remove_file(&file);
    ok
}

/// At start, before anything else. True = a copy with full rights takes over, this one has to close.
pub fn hand_over() -> bool {
    if cfg!(feature = "devtest") || crate::is_elevated() || std::env::args().any(|a| a == "--restarted") {
        return false;
    }
    let Some(cfg) = RemoteConfig::load().filter(|c| c.run_as_admin) else { return false };
    // After the exe was moved the entry still names the old place: ask once more, `keep_task` renews it.
    let known = this_exe().is_some_and(|e| e == cfg.admin_task_exe);
    (known && schtasks(&["/run", "/tn", &task_name()])) || crate::restart_as_admin()
}

/// Makes or renews the entry. Needs full rights, does nothing without them.
pub fn keep_task(cfg: &mut RemoteConfig) -> bool {
    let Some(exe) = this_exe().filter(|_| crate::is_elevated()) else { return false };
    if cfg.admin_task_exe == exe {
        return true;
    }
    if !create_task(&exe) {
        return false;
    }
    cfg.admin_task_exe = exe;
    cfg.save();
    true
}

pub fn drop_task(cfg: &mut RemoteConfig) {
    if !cfg.admin_task_exe.is_empty() {
        schtasks(&["/delete", "/f", "/tn", &task_name()]);
        cfg.admin_task_exe.clear();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn task_definition_survives_odd_folder_names() {
        let x = super::task_xml("PC\\An & Co", r"D:\A & B\<x>\QRShare.exe");
        assert!(x.contains(r"<Command>D:\A &amp; B\&lt;x&gt;\QRShare.exe</Command>"));
        assert!(x.contains("<UserId>PC\\An &amp; Co</UserId>"));
    }
}
