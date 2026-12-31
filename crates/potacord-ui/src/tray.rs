#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Restore,
    ToggleMute,
    ToggleDeafen,
    LeaveVoice,
    Quit,
}

#[cfg(windows)]
mod imp {
    use super::TrayEvent;
    use eframe::egui;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{HBITMAP, CreateBitmap, DeleteObject};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        HICON, ICONINFO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RETURNCMD, TrackPopupMenu, TranslateMessage, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_RBUTTONUP, WM_USER, WNDCLASSW,
    };
    use windows::core::{PCWSTR, w};

    const WM_TRAY_ICON: u32 = WM_USER + 42;
    const WM_TRAY_QUIT_THREAD: u32 = WM_USER + 43;
    const ID_RESTORE: usize = 1001;
    const ID_MUTE: usize = 1002;
    const ID_DEAFEN: usize = 1003;
    const ID_LEAVE: usize = 1004;
    const ID_QUIT: usize = 1005;

    struct TrayShared {
        tx: mpsc::Sender<TrayEvent>,
        ctx: egui::Context,
        muted: Arc<AtomicBool>,
        deafened: Arc<AtomicBool>,
        in_voice: Arc<AtomicBool>,
    }

    static SHARED: OnceLock<Mutex<Option<TrayShared>>> = OnceLock::new();

    pub struct TrayHandle {
        hwnd: isize,
        muted: Arc<AtomicBool>,
        deafened: Arc<AtomicBool>,
        in_voice: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn spawn(ctx: egui::Context) -> Option<(Self, mpsc::Receiver<TrayEvent>)> {
            let (tx, rx) = mpsc::channel();
            let muted = Arc::new(AtomicBool::new(false));
            let deafened = Arc::new(AtomicBool::new(false));
            let in_voice = Arc::new(AtomicBool::new(false));

            let slot = SHARED.get_or_init(|| Mutex::new(None));
            if let Ok(mut g) = slot.lock() {
                *g = Some(TrayShared {
                    tx,
                    ctx,
                    muted: Arc::clone(&muted),
                    deafened: Arc::clone(&deafened),
                    in_voice: Arc::clone(&in_voice),
                });
            }

            let (hwnd_tx, hwnd_rx) = mpsc::channel::<isize>();
            let thread = std::thread::Builder::new()
                .name("potacord-tray".to_string())
                .spawn(move || unsafe {
                    run_tray_loop(hwnd_tx);
                })
                .ok()?;

            let hwnd = hwnd_rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?;
            if hwnd == 0 {
                return None;
            }
            Some((
                Self {
                    hwnd,
                    muted,
                    deafened,
                    in_voice,
                    thread: Some(thread),
                },
                rx,
            ))
        }

        pub fn sync_state(&self, muted: bool, deafened: bool, in_voice: bool) {
            self.muted.store(muted, Ordering::Relaxed);
            self.deafened.store(deafened, Ordering::Relaxed);
            self.in_voice.store(in_voice, Ordering::Relaxed);
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            if self.hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(self.hwnd as _), WM_TRAY_QUIT_THREAD, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            if let Some(slot) = SHARED.get() {
                if let Ok(mut g) = slot.lock() {
                    *g = None;
                }
            }
        }
    }

    unsafe fn create_potato_icon() -> Option<HICON> {
        let w = 16i32;
        let h = 16i32;
        // 16x16 BGRA icon: rounded golden potato with dark outline & bright highlight
        let mut pixels = vec![0u32; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let dx = (x as f32 - 7.5) / 6.5;
                let dy = (y as f32 - 7.5) / 5.5;
                let d2 = dx * dx + dy * dy;
                let idx = (y * w + x) as usize;
                if d2 <= 0.78 {
                    let hi = (dx + 0.3) * (dx + 0.3) + (dy + 0.3) * (dy + 0.3) < 0.28;
                    pixels[idx] = if hi { 0xFF8CD2FF } else { 0xFF4BA2E8 }; // BGRA warm potato
                } else if d2 <= 1.05 {
                    pixels[idx] = 0xFF20486E; // dark outline
                } else {
                    pixels[idx] = 0x00000000;
                }
            }
        }
        let color_bmp: HBITMAP =
            CreateBitmap(w, h, 1, 32, Some(pixels.as_ptr() as *const core::ffi::c_void));
        let mask = vec![0u8; (w * h / 8) as usize];
        let mask_bmp: HBITMAP = CreateBitmap(w, h, 1, 1, Some(mask.as_ptr() as *const _));
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        icon
    }

    fn emit(ev: TrayEvent) {
        if let Some(slot) = SHARED.get() {
            if let Ok(g) = slot.lock() {
                if let Some(sh) = g.as_ref() {
                    let _ = sh.tx.send(ev);
                    sh.ctx.request_repaint();
                }
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY_ICON => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONUP || mouse_msg == WM_LBUTTONDBLCLK {
                    emit(TrayEvent::Restore);
                } else if mouse_msg == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                LRESULT(0)
            }
            WM_TRAY_QUIT_THREAD => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                match id {
                    ID_RESTORE => emit(TrayEvent::Restore),
                    ID_MUTE => emit(TrayEvent::ToggleMute),
                    ID_DEAFEN => emit(TrayEvent::ToggleDeafen),
                    ID_LEAVE => emit(TrayEvent::LeaveVoice),
                    ID_QUIT => emit(TrayEvent::Quit),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let (muted, deafened, in_voice) = SHARED
            .get()
            .and_then(|s| s.lock().ok())
            .and_then(|g| {
                g.as_ref().map(|sh| {
                    (
                        sh.muted.load(Ordering::Relaxed),
                        sh.deafened.load(Ordering::Relaxed),
                        sh.in_voice.load(Ordering::Relaxed),
                    )
                })
            })
            .unwrap_or((false, false, false));

        let _ = AppendMenuW(menu, MF_STRING, ID_RESTORE, w!("Abrir Potacord"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING | if muted { MF_CHECKED } else { MF_UNCHECKED },
            ID_MUTE,
            w!("Silenciar micrófono"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if deafened { MF_CHECKED } else { MF_UNCHECKED },
            ID_DEAFEN,
            w!("Ensordecer audio"),
        );
        if in_voice {
            let _ = AppendMenuW(menu, MF_STRING, ID_LEAVE, w!("Colgar llamada"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Salir de Potacord"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            ID_RESTORE => emit(TrayEvent::Restore),
            ID_MUTE => emit(TrayEvent::ToggleMute),
            ID_DEAFEN => emit(TrayEvent::ToggleDeafen),
            ID_LEAVE => emit(TrayEvent::LeaveVoice),
            ID_QUIT => emit(TrayEvent::Quit),
            _ => {}
        }
    }

    unsafe fn run_tray_loop(hwnd_tx: mpsc::Sender<isize>) {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("PotacordTrayWndClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            class_name,
            w!("PotacordTray"),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        ) else {
            let _ = hwnd_tx.send(0);
            return;
        };

        let icon = create_potato_icon();
        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_TIP | if icon.is_some() { NIF_ICON } else { Default::default() };
        nid.uCallbackMessage = WM_TRAY_ICON;
        if let Some(h) = icon {
            nid.hIcon = h;
        }
        let tip: Vec<u16> = "Potacord — Discord ligero".encode_utf16().collect();
        let n = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let _ = hwnd_tx.send(hwnd.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if let Some(h) = icon {
            let _ = DestroyIcon(h);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::TrayEvent;
    use eframe::egui;
    use std::sync::mpsc;

    pub struct TrayHandle;
    impl TrayHandle {
        pub fn spawn(_ctx: egui::Context) -> Option<(Self, mpsc::Receiver<TrayEvent>)> {
            None
        }
        pub fn sync_state(&self, _muted: bool, _deafened: bool, _in_voice: bool) {}
    }
}

pub use imp::TrayHandle;
