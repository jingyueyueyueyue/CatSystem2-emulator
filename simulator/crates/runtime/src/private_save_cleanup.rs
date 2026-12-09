//! Remove only abandoned atomic-write sidecars in a private save directory.
//! Live or unqueryable writer processes retain their files.
use std::{collections::HashSet, path::{Path, PathBuf}, sync::{Mutex, OnceLock}};

pub(super) fn before_write(path:&Path) {
    static VISITED:OnceLock<Mutex<HashSet<PathBuf>>>=OnceLock::new();
    let Some(root)=path.parent() else {return;};
    let Ok(mut visited)=VISITED.get_or_init(Default::default).lock() else {return;};
    if visited.contains(root) {return;}
    let Ok(entries)=std::fs::read_dir(root) else {return;};
    visited.insert(root.to_path_buf());
    for entry in entries.flatten() {
        let name=entry.file_name();let Some(name)=name.to_str() else {continue;};
        let Some((base,suffix))=name.rsplit_once(".tmp-") else {continue;};
        let fields:Vec<_>=suffix.split('-').collect();
        if base.is_empty() || !(2..=3).contains(&fields.len())
            || fields.iter().any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())) {continue;}
        let Ok(pid)=fields[0].parse::<u32>() else {continue;};
        if pid==0 || running(pid)!=Some(false) {continue;}
        if entry.file_type().is_ok_and(|kind|kind.is_file()) {let _=std::fs::remove_file(entry.path());}
    }
}

#[cfg(windows)]
fn running(pid:u32)->Option<bool> {
    #[link(name="kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access:u32,inherit:i32,pid:u32)->*mut std::ffi::c_void;
        fn GetExitCodeProcess(handle:*mut std::ffi::c_void,code:*mut u32)->i32;
        fn CloseHandle(handle:*mut std::ffi::c_void)->i32;
    }
    let handle=unsafe {OpenProcess(0x1000,0,pid)};
    if handle.is_null() {return if std::io::Error::last_os_error().raw_os_error()==Some(87) {Some(false)} else {None};}
    let mut code=0;let success=unsafe {GetExitCodeProcess(handle,&mut code)};
    unsafe {CloseHandle(handle)};
    if success==0 {None} else {Some(code==259)}
}
#[cfg(any(target_os="linux",target_os="android"))]
fn running(pid:u32)->Option<bool> {
    match std::fs::metadata(format!("/proc/{pid}")) {
        Ok(_)=>Some(true),Err(error) if error.kind()==std::io::ErrorKind::NotFound=>Some(false),Err(_)=>None,
    }
}
#[cfg(not(any(windows,target_os="linux",target_os="android")))]
fn running(_pid:u32)->Option<bool> {None}
