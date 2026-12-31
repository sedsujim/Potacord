#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    Restore,
    OpenChannel(String),
    ToggleMute,
    ToggleDeafen,
    LeaveVoice,
    Quit,
}

#[cfg(windows)]
mod imp {
    use super::TrayEvent;
    use eframe::egui;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{HBITMAP, CreateBitmap, DeleteObject};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_LARGE_ICON, NIIF_NOSOUND,
        NIIF_RESPECT_QUIET_TIME, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK,
        NOTIFYICONDATAW, Shell_NotifyIconW,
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

    #[link(name = "winmm")]
    extern "system" {
        fn PlaySoundW(
            psz_sound: *const u8,
            hmod: *const core::ffi::c_void,
            fdw_sound: u32,
        ) -> i32;
    }

    const SND_ASYNC: u32 = 0x0001;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_MEMORY: u32 = 0x0004;

    const WM_TRAY_ICON: u32 = WM_USER + 42;
    const WM_TRAY_QUIT_THREAD: u32 = WM_USER + 43;
    const WM_TRAY_NOTIFY: u32 = WM_USER + 44;
    const ID_RESTORE: usize = 1001;
    const ID_MUTE: usize = 1002;
    const ID_DEAFEN: usize = 1003;
    const ID_LEAVE: usize = 1004;
    const ID_QUIT: usize = 1005;

    struct PendingToast {
        title: String,
        body: String,
        channel_id: String,
    }

    struct TrayShared {
        tx: mpsc::Sender<TrayEvent>,
        ctx: egui::Context,
        muted: Arc<AtomicBool>,
        deafened: Arc<AtomicBool>,
        in_voice: Arc<AtomicBool>,
        hwnd: Arc<AtomicIsize>,
        pending_toasts: Arc<Mutex<VecDeque<PendingToast>>>,
        last_notified_channel: Mutex<String>,
        balloon_icon: AtomicIsize,
    }

    static SHARED: OnceLock<Mutex<Option<TrayShared>>> = OnceLock::new();
    static CHIME_WAV: OnceLock<Vec<u8>> = OnceLock::new();

    #[derive(Clone, Default)]
    pub struct TrayNotifier {
        hwnd: Arc<AtomicIsize>,
        pending_toasts: Arc<Mutex<VecDeque<PendingToast>>>,
    }

    impl TrayNotifier {
        pub fn show_notification(
            &self,
            title: &str,
            body: &str,
            channel_id: &str,
            show_popup: bool,
            play_sound: bool,
        ) {
            if play_sound {
                play_chime_async();
            }
            if !show_popup {
                return;
            }
            let hwnd = self.hwnd.load(Ordering::Acquire);
            if hwnd == 0 {
                return;
            }
            if let Ok(mut q) = self.pending_toasts.lock() {
                if q.len() >= 16 {
                    q.pop_front();
                }
                q.push_back(PendingToast {
                    title: title.to_string(),
                    body: body.to_string(),
                    channel_id: channel_id.to_string(),
                });
            }
            unsafe {
                let _ = PostMessageW(HWND(hwnd as _), WM_TRAY_NOTIFY, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub struct TrayHandle {
        hwnd: Arc<AtomicIsize>,
        muted: Arc<AtomicBool>,
        deafened: Arc<AtomicBool>,
        in_voice: Arc<AtomicBool>,
        pending_toasts: Arc<Mutex<VecDeque<PendingToast>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn spawn(ctx: egui::Context) -> Option<(Self, mpsc::Receiver<TrayEvent>)> {
            let (tx, rx) = mpsc::channel();
            let muted = Arc::new(AtomicBool::new(false));
            let deafened = Arc::new(AtomicBool::new(false));
            let in_voice = Arc::new(AtomicBool::new(false));
            let hwnd_atomic = Arc::new(AtomicIsize::new(0));
            let pending_toasts = Arc::new(Mutex::new(VecDeque::new()));

            let slot = SHARED.get_or_init(|| Mutex::new(None));
            if let Ok(mut g) = slot.lock() {
                *g = Some(TrayShared {
                    tx,
                    ctx,
                    muted: Arc::clone(&muted),
                    deafened: Arc::clone(&deafened),
                    in_voice: Arc::clone(&in_voice),
                    hwnd: Arc::clone(&hwnd_atomic),
                    pending_toasts: Arc::clone(&pending_toasts),
                    last_notified_channel: Mutex::new(String::new()),
                    balloon_icon: AtomicIsize::new(0),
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
            hwnd_atomic.store(hwnd, Ordering::Release);
            Some((
                Self {
                    hwnd: hwnd_atomic,
                    muted,
                    deafened,
                    in_voice,
                    pending_toasts,
                    thread: Some(thread),
                },
                rx,
            ))
        }

        pub fn notifier(&self) -> TrayNotifier {
            TrayNotifier {
                hwnd: Arc::clone(&self.hwnd),
                pending_toasts: Arc::clone(&self.pending_toasts),
            }
        }

        pub fn sync_state(&self, muted: bool, deafened: bool, in_voice: bool) {
            self.muted.store(muted, Ordering::Relaxed);
            self.deafened.store(deafened, Ordering::Relaxed);
            self.in_voice.store(in_voice, Ordering::Relaxed);
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            let hwnd = self.hwnd.swap(0, Ordering::AcqRel);
            if hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(hwnd as _), WM_TRAY_QUIT_THREAD, WPARAM(0), LPARAM(0));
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

    fn build_chime_wav() -> Vec<u8> {
        let sample_rate: u32 = 48_000;
        let total_ms = 180u32;
        let total_samples = (sample_rate * total_ms / 1000) as usize;
        let split = (sample_rate * 78 / 1000) as usize; // E5 -> B5 transition
        let two_pi = std::f32::consts::TAU;
        let mut pcm = Vec::with_capacity(total_samples * 2);

        for i in 0..total_samples {
            let t = i as f32 / sample_rate as f32;
            let (freq, local_t, seg_len) = if i < split {
                (659.25_f32, i as f32 / sample_rate as f32, split as f32 / sample_rate as f32)
            } else {
                (
                    987.77_f32,
                    (i - split) as f32 / sample_rate as f32,
                    (total_samples - split) as f32 / sample_rate as f32,
                )
            };
            let attack = (local_t / 0.006).min(1.0);
            let decay = (-local_t * 15.0).exp();
            let tail = ((seg_len - local_t) / 0.008).clamp(0.0, 1.0);
            let env = attack * decay * tail;
            let fundamental = (two_pi * freq * t).sin();
            let overtone = 0.25 * (two_pi * freq * 2.0 * t).sin() * (-local_t * 28.0).exp();
            let sample = ((fundamental + overtone) * env * 0.26).clamp(-0.95, 0.95);
            let s16 = (sample * i16::MAX as f32) as i16;
            pcm.extend_from_slice(&s16.to_le_bytes());
        }

        let data_len = pcm.len() as u32;
        let mut wav = Vec::with_capacity(44 + pcm.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(&pcm);
        wav
    }

    fn play_chime_async() {
        let wav = CHIME_WAV.get_or_init(build_chime_wav);
        unsafe {
            let _ = PlaySoundW(
                wav.as_ptr(),
                core::ptr::null(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }

    fn copy_utf16_trunc(dst: &mut [u16], s: &str) {
        if dst.is_empty() {
            return;
        }
        let max_units = dst.len() - 1;
        let mut pos = 0usize;
        let mut buf = [0u16; 2];
        for ch in s.chars() {
            let encoded = ch.encode_utf16(&mut buf);
            if pos + encoded.len() > max_units {
                break;
            }
            dst[pos..pos + encoded.len()].copy_from_slice(encoded);
            pos += encoded.len();
        }
        dst[pos] = 0;
    }

    unsafe fn create_potato_icon(size: u32) -> Option<HICON> {
        let icon_bytes = include_bytes!("../../../assets/potacord_icon_64.png");
        let img = image::load_from_memory(icon_bytes).ok()?;
        let resized = img
            .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        let w = size as i32;
        let h = size as i32;
        let mut pixels = vec![0u32; (w * h) as usize];
        for (i, px) in resized.pixels().enumerate() {
            let [r, g, b, a] = px.0;
            // BGRA packed as little-endian u32 -> 0xAARRGGBB
            pixels[i] = ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        }
        let color_bmp: HBITMAP =
            CreateBitmap(w, h, 1, 32, Some(pixels.as_ptr() as *const core::ffi::c_void));
        let mask = vec![0u8; ((w * h + 7) / 8) as usize];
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

    unsafe fn display_pending_toast(hwnd: HWND) {
        let (toast_opt, balloon_raw) = SHARED
            .get()
            .and_then(|s| s.lock().ok())
            .and_then(|g| {
                g.as_ref().map(|sh| {
                    let mut last = None;
                    if let Ok(mut q) = sh.pending_toasts.lock() {
                        while let Some(t) = q.pop_front() {
                            last = Some(t);
                        }
                    }
                    if let Some(ref t) = last {
                        if let Ok(mut cid) = sh.last_notified_channel.lock() {
                            *cid = t.channel_id.clone();
                        }
                    }
                    (last, sh.balloon_icon.load(Ordering::Acquire))
                })
            })
            .unwrap_or((None, 0));

        let Some(toast) = toast_opt else {
            return;
        };

        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_INFO;
        copy_utf16_trunc(&mut nid.szInfoTitle, &toast.title);
        copy_utf16_trunc(&mut nid.szInfo, &toast.body);
        if balloon_raw != 0 {
            nid.hBalloonIcon = HICON(balloon_raw as _);
            nid.dwInfoFlags =
                NIIF_USER | NIIF_LARGE_ICON | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        } else {
            nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        }
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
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
                } else if mouse_msg == NIN_BALLOONUSERCLICK {
                    let cid = SHARED
                        .get()
                        .and_then(|s| s.lock().ok())
                        .and_then(|g| {
                            g.as_ref().and_then(|sh| {
                                sh.last_notified_channel.lock().ok().map(|c| c.clone())
                            })
                        })
                        .unwrap_or_default();
                    if cid.is_empty() {
                        emit(TrayEvent::Restore);
                    } else {
                        emit(TrayEvent::OpenChannel(cid));
                    }
                }
                LRESULT(0)
            }
            WM_TRAY_NOTIFY => {
                display_pending_toast(hwnd);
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

        let icon = create_potato_icon(32);
        let balloon_icon = create_potato_icon(48);
        if let Some(slot) = SHARED.get() {
            if let Ok(g) = slot.lock() {
                if let Some(sh) = g.as_ref() {
                    sh.hwnd.store(hwnd.0 as isize, Ordering::Release);
                    if let Some(bh) = balloon_icon {
                        sh.balloon_icon.store(bh.0 as isize, Ordering::Release);
                    }
                }
            }
        }

        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags =
            NIF_MESSAGE | NIF_TIP | if icon.is_some() { NIF_ICON } else { Default::default() };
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
        if let Some(slot) = SHARED.get() {
            if let Ok(g) = slot.lock() {
                if let Some(sh) = g.as_ref() {
                    sh.balloon_icon.store(0, Ordering::Release);
                }
            }
        }
        if let Some(h) = balloon_icon {
            let _ = DestroyIcon(h);
        }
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

    #[derive(Clone, Default)]
    pub struct TrayNotifier;
    impl TrayNotifier {
        pub fn show_notification(
            &self,
            _title: &str,
            _body: &str,
            _channel_id: &str,
            _show_popup: bool,
            _play_sound: bool,
        ) {
        }
    }

    pub struct TrayHandle;
    impl TrayHandle {
        pub fn spawn(_ctx: egui::Context) -> Option<(Self, mpsc::Receiver<TrayEvent>)> {
            None
        }
        pub fn notifier(&self) -> TrayNotifier {
            TrayNotifier
        }
        pub fn sync_state(&self, _muted: bool, _deafened: bool, _in_voice: bool) {}
    }
}

pub use imp::{TrayHandle, TrayNotifier};
