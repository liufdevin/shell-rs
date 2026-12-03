use std::{ffi::OsStr, fs, io::Write as _, path::Path};

use sha2::{Digest as _, Sha256};

const CONSOLE_SHA256: &str = "c3c4ef87d82df9f672138cdc3407e9c8029e50a1a6abe3c255a7b596d0235514";
const CLEANUP_OFFSET: usize = 0x760;
const CLEANUP_ENTRY: &[u8] = &[0x51, 0xe8, 0xda, 0xfd, 0xff, 0xff];
const BATCH_EXIT_OFFSET: usize = 0x3fa8;
const BATCH_EXIT_ENTRY: &[u8] = &[0x0f, 0x8d, 0x37, 0x01, 0x00, 0x00];
const CONSOLE_LIBVIEW_OFFSET: usize = 0x75b8;
const CONSOLE_LIBVIEW_NAME: &[u8] = b"USBProproc_libview.dll\0";

const LIBVIEW_SHA256: &str = "756027023f31f21b04f165ea3350e9f8362a10723f3c6e1cc1bba12fe3e0e0c5";
const LIBVIEW_USBPRO_OFFSET: usize = 0x305c;
const LIBVIEW_USBPRO_NAME: &[u8] = b"USBProProc.dll\0";

const USBPRO_SHA256: &str = "29f012c2d129d551a45c4d5209606c70f138f9e116b1ba8c0e7b010cc575f519";
const USBPRO_ANIMATE_OFFSET: usize = 0xe2ae;
// `push 0x10 (AW_CENTER); push 0x1f4 (500ms); push ecx (hWnd); call [AnimateWindow]`
// USBProProc.dll runs this legacy GUI splash animation on the hidden message-receiver window
// created by USBProproc_libview.dll, causing a blank top-level window to flash for 500ms on
// every PhoenixConsole start. Jumping over it (`eb 0c`) skips the call while leaving the
// relocated IAT operand at 0xe2b8 untouched for ASLR.
const USBPRO_ANIMATE_ENTRY: &[u8] = &[
    0x6a, 0x10, 0x68, 0xf4, 0x01, 0x00, 0x00, 0x51, 0xff, 0x15, 0xf4, 0xe3, 0x03, 0x10,
];
const USBPRO_ANIMATE_SKIP: &[u8] = &[0xeb, 0x0c];

pub(super) struct PreparedConsole {
    program: tempfile::TempPath,
    _libview: Option<tempfile::TempPath>,
    _usbpro: Option<tempfile::TempPath>,
}

impl PreparedConsole {
    pub(super) fn path(&self) -> &Path {
        self.program.as_ref()
    }

    pub(super) fn as_os_str(&self) -> &OsStr {
        self.program.as_os_str()
    }
}

fn replace_c_string(
    image: &mut [u8],
    offset: usize,
    expected: &[u8],
    replacement: &str,
) -> Result<(), String> {
    if !replacement.is_ascii() || replacement.len() >= expected.len() {
        return Err(format!(
            "Replacement DLL name {replacement:?} does not fit slot of {} bytes",
            expected.len()
        ));
    }
    let Some(slot) = image.get_mut(offset..offset + expected.len()) else {
        return Err("DLL name slot is out of bounds".into());
    };
    if slot != expected {
        return Err("Unexpected DLL name slot contents".into());
    }
    slot.fill(0);
    slot[..replacement.len()].copy_from_slice(replacement.as_bytes());
    Ok(())
}

fn guarded_image(mut image: Vec<u8>, libview_name: Option<&str>) -> Result<Vec<u8>, String> {
    if format!("{:x}", Sha256::digest(&image)) != CONSOLE_SHA256
        || image.get(CLEANUP_OFFSET..CLEANUP_OFFSET + CLEANUP_ENTRY.len()) != Some(CLEANUP_ENTRY)
        || image.get(BATCH_EXIT_OFFSET..BATCH_EXIT_OFFSET + BATCH_EXIT_ENTRY.len())
            != Some(BATCH_EXIT_ENTRY)
    {
        return Err("Unsupported PhoenixConsole build: cannot safely disable its global adb.exe cleanup. Use the supplied PhoenixConsole 2.1.0 tool.".into());
    }
    image[CLEANUP_OFFSET..CLEANUP_OFFSET + 3].copy_from_slice(&[0x31, 0xc0, 0xc3]);
    image[BATCH_EXIT_OFFSET..BATCH_EXIT_OFFSET + BATCH_EXIT_ENTRY.len()].fill(0x90);
    if let Some(name) = libview_name {
        replace_c_string(
            &mut image,
            CONSOLE_LIBVIEW_OFFSET,
            CONSOLE_LIBVIEW_NAME,
            name,
        )?;
    }
    Ok(image)
}

fn silent_usbpro_image(mut image: Vec<u8>) -> Option<Vec<u8>> {
    if format!("{:x}", Sha256::digest(&image)) != USBPRO_SHA256
        || image.get(USBPRO_ANIMATE_OFFSET..USBPRO_ANIMATE_OFFSET + USBPRO_ANIMATE_ENTRY.len())
            != Some(USBPRO_ANIMATE_ENTRY)
    {
        return None;
    }
    image[USBPRO_ANIMATE_OFFSET..USBPRO_ANIMATE_OFFSET + USBPRO_ANIMATE_SKIP.len()]
        .copy_from_slice(USBPRO_ANIMATE_SKIP);
    Some(image)
}

fn silent_libview_image(mut image: Vec<u8>, usbpro_name: &str) -> Option<Vec<u8>> {
    if format!("{:x}", Sha256::digest(&image)) != LIBVIEW_SHA256 {
        return None;
    }
    replace_c_string(
        &mut image,
        LIBVIEW_USBPRO_OFFSET,
        LIBVIEW_USBPRO_NAME,
        usbpro_name,
    )
    .ok()?;
    Some(image)
}

fn write_temp_binary(
    tool_dir: &Path,
    prefix: &str,
    suffix: &str,
    rand_bytes: usize,
    bytes: &[u8],
) -> Result<tempfile::TempPath, String> {
    let mut copy = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(suffix)
        .rand_bytes(rand_bytes)
        .tempfile_in(tool_dir)
        .map_err(|error| {
            format!("Cannot create a private console copy in the tool folder: {error}")
        })?;
    copy.write_all(bytes)
        .and_then(|_| copy.flush())
        .map_err(|error| error.to_string())?;
    Ok(copy.into_temp_path())
}

fn prepare_silent_dlls(
    tool_dir: &Path,
) -> Option<(String, tempfile::TempPath, tempfile::TempPath)> {
    let usbpro_raw = fs::read(tool_dir.join("USBProProc.dll")).ok()?;
    let libview_raw = fs::read(tool_dir.join("USBProproc_libview.dll")).ok()?;
    let usbpro_patched = silent_usbpro_image(usbpro_raw)?;
    // `.slf-` (5) + 5 random ASCII chars + `.dll` (4) = 14 bytes, fitting `USBProProc.dll\0`.
    let usbpro_temp = write_temp_binary(tool_dir, ".slf-", ".dll", 5, &usbpro_patched).ok()?;
    let usbpro_name = usbpro_temp.file_name()?.to_str()?.to_owned();
    let libview_patched = silent_libview_image(libview_raw, &usbpro_name)?;
    // `.slf-lv-` (8) + 6 random ASCII chars + `.dll` (4) = 18 bytes, fitting `USBProproc_libview.dll\0`.
    let libview_temp = write_temp_binary(tool_dir, ".slf-lv-", ".dll", 6, &libview_patched).ok()?;
    let libview_name = libview_temp.file_name()?.to_str()?.to_owned();
    Some((libview_name, libview_temp, usbpro_temp))
}

pub(super) fn prepare_console(tool_dir: &Path) -> Result<PreparedConsole, String> {
    let image = fs::read(tool_dir.join("PhoenixConsole.exe")).map_err(|error| error.to_string())?;
    let (libview_name, libview, usbpro) = match prepare_silent_dlls(tool_dir) {
        Some((name, libview, usbpro)) => (Some(name), Some(libview), Some(usbpro)),
        None => (None, None, None),
    };
    let image = guarded_image(image, libview_name.as_deref())?;
    let program = write_temp_binary(tool_dir, ".shelllf-console-", ".exe", 6, &image)?;
    Ok(PreparedConsole {
        program,
        _libview: libview,
        _usbpro: usbpro,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_verified_console_has_its_global_adb_cleanup_disabled() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("dist/PhoenixConsole_Windows/PhoenixConsole.exe");
        let original = fs::read(path).unwrap();
        let patched = guarded_image(original.clone(), None).unwrap();
        assert_eq!(&patched[..CLEANUP_OFFSET], &original[..CLEANUP_OFFSET]);
        assert_eq!(
            &patched[CLEANUP_OFFSET..CLEANUP_OFFSET + 3],
            &[0x31, 0xc0, 0xc3]
        );
        assert_eq!(
            &patched[CLEANUP_OFFSET + 3..BATCH_EXIT_OFFSET],
            &original[CLEANUP_OFFSET + 3..BATCH_EXIT_OFFSET]
        );
        assert_eq!(
            &patched[BATCH_EXIT_OFFSET..BATCH_EXIT_OFFSET + 6],
            &[0x90; 6]
        );
        assert_eq!(
            &patched[BATCH_EXIT_OFFSET + 6..],
            &original[BATCH_EXIT_OFFSET + 6..]
        );
        assert!(guarded_image(patched, None).is_err());
        assert!(guarded_image(vec![], None).is_err());
    }

    #[test]
    fn verified_dlls_skip_splash_animation_without_touching_relocations() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/PhoenixConsole_Windows");
        let usbpro_orig = fs::read(dir.join("USBProProc.dll")).unwrap();
        let usbpro_patched = silent_usbpro_image(usbpro_orig.clone()).unwrap();
        assert_eq!(
            &usbpro_patched[..USBPRO_ANIMATE_OFFSET],
            &usbpro_orig[..USBPRO_ANIMATE_OFFSET]
        );
        assert_eq!(
            &usbpro_patched[USBPRO_ANIMATE_OFFSET..USBPRO_ANIMATE_OFFSET + 2],
            USBPRO_ANIMATE_SKIP
        );
        assert_eq!(
            &usbpro_patched[USBPRO_ANIMATE_OFFSET + 2..],
            &usbpro_orig[USBPRO_ANIMATE_OFFSET + 2..]
        );
        assert!(silent_usbpro_image(usbpro_patched).is_none());

        let libview_orig = fs::read(dir.join("USBProproc_libview.dll")).unwrap();
        let libview_patched = silent_libview_image(libview_orig.clone(), ".slf-12345.dll").unwrap();
        assert_eq!(
            &libview_patched[LIBVIEW_USBPRO_OFFSET..LIBVIEW_USBPRO_OFFSET + 15],
            b".slf-12345.dll\0"
        );
        assert!(silent_libview_image(libview_orig, "too_long_dll_name.dll").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn private_console_runs_help_and_leaves_the_original_unchanged() {
        use std::os::windows::process::CommandExt as _;
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/PhoenixConsole_Windows");
        let original = fs::read(directory.join("PhoenixConsole.exe")).unwrap();
        let original_libview = fs::read(directory.join("USBProproc_libview.dll")).unwrap();
        let original_usbpro = fs::read(directory.join("USBProProc.dll")).unwrap();
        let program = prepare_console(&directory).unwrap();
        let output = std::process::Command::new(program.as_os_str())
            .current_dir(&directory)
            .arg("-h")
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("--no-adb"));
        assert_eq!(
            fs::read(directory.join("PhoenixConsole.exe")).unwrap(),
            original
        );
        assert_eq!(
            fs::read(directory.join("USBProproc_libview.dll")).unwrap(),
            original_libview
        );
        assert_eq!(
            fs::read(directory.join("USBProProc.dll")).unwrap(),
            original_usbpro
        );
        let paths = [
            program.path().to_path_buf(),
            program._libview.as_ref().unwrap().to_path_buf(),
            program._usbpro.as_ref().unwrap().to_path_buf(),
        ];
        drop(program);
        for path in paths {
            assert!(!path.exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn private_console_initializes_silently_without_showing_any_window() {
        use std::os::windows::process::CommandExt as _;
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/PhoenixConsole_Windows");
        let dummy = tempfile::Builder::new().suffix(".img").tempfile().unwrap();
        fs::write(
            dummy.path(),
            [b"IMAGEWTY".as_slice(), &[0u8; 4096]].concat(),
        )
        .unwrap();
        let program = prepare_console(&directory).unwrap();
        let started = std::time::Instant::now();
        let output = std::process::Command::new(program.as_os_str())
            .current_dir(&directory)
            .args(["--no-adb", "--list-parts", "-p"])
            .arg(dummy.path())
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Confirms USBProproc_libview.dll and USBProProc.dll loaded and initialized cleanly.
        assert!(
            stdout.contains("List partitions of image:"),
            "stdout: {stdout}"
        );
        // Without the AnimateWindow bypass, init always blocks at least 500ms animating the window.
        assert!(
            started.elapsed() < std::time::Duration::from_millis(450),
            "expected init without 500ms AnimateWindow delay, took {:?}",
            started.elapsed()
        );
    }
}
