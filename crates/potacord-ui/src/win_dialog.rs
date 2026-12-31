use std::path::PathBuf;

/// Opens a native Windows file picker (`GetOpenFileNameW`) for images & attachments.
#[cfg(windows)]
pub fn pick_files_to_upload() -> Vec<PathBuf> {
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows::core::{PCWSTR, PWSTR};

    unsafe {
        let mut buf = vec![0u16; 32 * 1024];
        let filter: Vec<u16> =
            "Imágenes (*.png;*.jpg;*.jpeg;*.gif;*.webp)\0*.png;*.jpg;*.jpeg;*.gif;*.webp\0Todos los archivos (*.*)\0*.*\0\0"
                .encode_utf16()
                .collect();
        let title: Vec<u16> = "Seleccionar fotos o archivos\0".encode_utf16().collect();

        let mut ofn = OPENFILENAMEW::default();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = PCWSTR(filter.as_ptr());
        ofn.lpstrFile = PWSTR(buf.as_mut_ptr());
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = PCWSTR(title.as_ptr());
        ofn.Flags = OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_ALLOWMULTISELECT
            | OFN_NOCHANGEDIR;

        if !GetOpenFileNameW(&mut ofn).as_bool() {
            return Vec::new();
        }

        // Parse double-NUL-terminated string buffer (single file OR dir + filenames).
        let mut parts = Vec::new();
        let mut start = 0usize;
        while start < buf.len() {
            if buf[start] == 0 {
                break;
            }
            let mut end = start;
            while end < buf.len() && buf[end] != 0 {
                end += 1;
            }
            parts.push(String::from_utf16_lossy(&buf[start..end]));
            start = end + 1;
        }
        if parts.is_empty() {
            return Vec::new();
        }
        if parts.len() == 1 {
            vec![PathBuf::from(&parts[0])]
        } else {
            let dir = PathBuf::from(&parts[0]);
            parts[1..].iter().map(|f| dir.join(f)).collect()
        }
    }
}

#[cfg(not(windows))]
pub fn pick_files_to_upload() -> Vec<PathBuf> {
    Vec::new()
}
