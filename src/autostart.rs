//! Start with Windows through Task Scheduler: a Run key can't start an
//! elevated program without a UAC prompt.

use crate::system;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Globalization::{CP_OEMCP, MultiByteToWideChar};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken};

/// The running exe, open without write or delete sharing: nobody can put another
/// file in its place that `enable` would then install.
static OWN_EXE: OnceLock<File> = OnceLock::new();

/// Call once at startup.
pub fn init() {
    let own = std::env::current_exe().and_then(|p| File::options().read(true).share_mode(FILE_SHARE_READ).open(p));
    if let Ok(file) = own {
        _ = OWN_EXE.set(file);
        // A newer version was started by hand: Windows should start it next time too.
        if enabled() {
            _ = install();
        }
    }
}

/// Every user has a task of their own.
fn task_name() -> io::Result<String> {
    Ok(format!("sys-stats {}", current_user_sid()?))
}

/// Task Scheduler keeps one file per task, so no process is needed to look.
pub fn enabled() -> bool {
    task_name().is_ok_and(|name| system::system_dir().join("Tasks").join(name).exists())
}

/// The task runs elevated, so it must not point at a file that unprivileged
/// programs can replace: it gets its own copy in Program Files. The task
/// definition passes through the same folder for the same reason.
pub fn enable() -> io::Result<()> {
    let user = current_user_sid()?;
    let copy = install()?;
    let xml = copy.with_file_name("task.xml");
    let text = format!("\u{feff}{}", task_xml(&user, &copy.to_string_lossy()));
    fs::write(&xml, text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>())?;
    let result = schtasks(&["/Create", "/F", "/TN", &task_name()?, "/XML", &xml.to_string_lossy()]);
    let _ = fs::remove_file(xml);
    result
}

/// Puts this program into Program Files unless it is there already.
fn install() -> io::Result<PathBuf> {
    let copy = installed_exe()?;
    if same_file(&std::env::current_exe()?, &copy) {
        return Ok(copy);
    }
    let mut own = OWN_EXE.get().ok_or_else(|| io::Error::other("the program file could not be locked"))?;
    let mut bytes = Vec::new();
    own.seek(SeekFrom::Start(0))?;
    own.read_to_end(&mut bytes)?;
    if fs::read(&copy).ok().as_ref() != Some(&bytes) {
        fs::create_dir_all(copy.with_file_name(""))?;
        fs::write(&copy, bytes)?;
    }
    Ok(copy)
}

pub fn disable() -> io::Result<()> {
    schtasks(&["/Delete", "/F", "/TN", &task_name()?])?;
    // Fails harmlessly when this process is that copy.
    let copy = installed_exe()?;
    if fs::remove_file(&copy).is_ok() {
        let _ = fs::remove_dir(copy.with_file_name(""));
    }
    Ok(())
}

fn installed_exe() -> io::Result<PathBuf> {
    Ok(system::program_files()?.join(r"sys-stats\sys-stats.exe"))
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn schtasks(args: &[&str]) -> io::Result<()> {
    let output = std::process::Command::new(system::system_dir().join("schtasks.exe"))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if output.status.success() { Ok(()) } else { Err(io::Error::other(oem_text(&output.stderr))) }
}

/// Console tools write in the OEM code page, e.g. 866 on Russian Windows.
fn oem_text(bytes: &[u8]) -> String {
    let mut wide = vec![0u16; bytes.len()];
    let len = bytes.len() as i32;
    let n = unsafe { MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), len) };
    String::from_utf16_lossy(&wide[..n as usize]).trim().into()
}

fn current_user_sid() -> io::Result<String> {
    // u64 for alignment; TOKEN_USER plus the longest SID is 84 bytes.
    let mut buf = [0u64; 16];
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size_of_val(&buf) as u32, &mut len);
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(error);
        }
        let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid.cast::<u8>();
        Ok(sid_text(std::slice::from_raw_parts(sid, 8 + 4 * *sid.add(1) as usize)))
    }
}

/// S-revision-authority-subauthority...: the authority is a big-endian 48-bit
/// number, the subauthorities are little-endian.
fn sid_text(sid: &[u8]) -> String {
    let authority = sid[2..8].iter().fold(0u64, |n, b| n << 8 | *b as u64);
    let subs = sid[8..].chunks_exact(4).map(|c| format!("-{}", u32::from_le_bytes(c.try_into().unwrap())));
    format!("S-{}-{authority}", sid[0]) + &subs.collect::<String>()
}

/// Priority 5 is normal; the default 7 would starve the readings under load.
fn task_xml(user: &str, exe: &str) -> String {
    let (user, exe) = (escape(user), escape(exe));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{exe}</Command></Exec>
  </Actions>
</Task>
"#
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml() {
        assert_eq!(escape(r#"C:\a & b\<"it's">.exe"#), r"C:\a &amp; b\&lt;&quot;it&apos;s&quot;&gt;.exe");
        assert_eq!(escape("&amp;"), "&amp;amp;");
        assert!(task_xml("S-1-5-18", r"C:\R&D\x.exe").contains(r"<Command>C:\R&amp;D\x.exe</Command>"));
    }

    #[test]
    fn formats_sid() {
        let mut sid = vec![1, 2, 0, 0, 0, 0, 0, 5];
        sid.extend(21u32.to_le_bytes());
        sid.extend(4_000_000_000u32.to_le_bytes());
        assert_eq!(sid_text(&sid), "S-1-5-21-4000000000");
        assert!(current_user_sid().unwrap().starts_with("S-1-"));
    }
}
