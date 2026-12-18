//! FpsLite: overlay mínimo con FPS, GPU, CPU y latencia.
//!
//! - FPS y latencia: PresentMon.exe (Intel, junto al .exe) por ETW, sin
//!   inyectarse en los juegos. Se filtra por el proceso en primer plano.
//! - GPU: NVML (nvml.dll del driver de NVIDIA).
//! - CPU: GetSystemTimes.
//! - Ventana en capas, transparente a los clics, siempre encima.
//! - Alt+R muestra/oculta. Icono en la bandeja para salir.
#![windows_subsystem = "windows"]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::{BufRead, BufReader};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const ID_TOGGLE: usize = 1;
const ID_EXIT: usize = 2;
const HOTKEY_ID: i32 = 1;
const TICK_MS: u32 = 500;

struct Frame {
    pid: u32,
    at: Instant,
    ms: f64,
    lat: Option<f64>,
}

static FRAMES: Mutex<VecDeque<Frame>> = Mutex::new(VecDeque::new());
static VISIBLE: AtomicBool = AtomicBool::new(false);
static HOTKEY: AtomicBool = AtomicBool::new(false);
static PM_OK: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------- PresentMon

fn col(header: &[&str], name: &str) -> Option<usize> {
    header.iter().position(|h| *h == name)
}

fn presentmon_thread() {
    let exe = std::env::current_exe().unwrap().with_file_name("PresentMon.exe");
    // Al cerrar FpsLite, el job mata también a PresentMon.
    let job = unsafe { CreateJobObjectW(None, None) }.ok();
    if let Some(job) = job {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            let _ = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of_val(&info) as u32,
            );
        }
    }
    loop {
        if exe.exists() {
            let child = Command::new(&exe)
                .args([
                    "--output_stdout",
                    "--no_console_stats",
                    "--session_name",
                    "FpsLite",
                    "--stop_existing_session",
                    "--exclude",
                    "dwm.exe",
                    "--no_track_input",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .spawn();
            if let Ok(mut child) = child {
                if let Some(job) = job {
                    unsafe {
                        let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
                    }
                }
                let out = child.stdout.take().unwrap();
                let mut cols: Option<(usize, usize, Option<usize>, Option<usize>)> = None;
                for line in BufReader::new(out).lines().map_while(|l| l.ok()) {
                    let f: Vec<&str> = line.split(',').collect();
                    match cols {
                        None => {
                            if let (Some(p), Some(m)) = (col(&f, "ProcessID"), col(&f, "MsBetweenPresents")) {
                                cols = Some((p, m, col(&f, "MsCPUBusy"), col(&f, "MsUntilDisplayed")));
                                PM_OK.store(true, Ordering::Relaxed);
                            }
                        }
                        Some((p, m, busy, until)) => {
                            let num = |i: Option<usize>| i.and_then(|i| f.get(i)).and_then(|v| v.parse::<f64>().ok());
                            let (Some(pid), Some(ms)) = (f.get(p).and_then(|v| v.parse::<u32>().ok()), num(Some(m))) else {
                                continue;
                            };
                            let lat = match (num(busy), num(until)) {
                                (Some(b), Some(u)) => Some(b + u),
                                _ => None,
                            };
                            let now = Instant::now();
                            let mut q = FRAMES.lock().unwrap();
                            q.push_back(Frame { pid, at: now, ms, lat });
                            while q.front().is_some_and(|fr| now - fr.at > Duration::from_secs(3)) {
                                q.pop_front();
                            }
                        }
                    }
                }
                let _ = child.wait();
                PM_OK.store(false, Ordering::Relaxed);
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Procesos hijos directos de `pid` (p. ej. el proceso GPU de un navegador).
fn children(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            if e.th32ParentProcessID == pid {
                out.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// FPS y latencia media del último segundo de fotogramas de `pid`, si presenta.
fn stats_for(q: &VecDeque<Frame>, pid: u32) -> Option<(f64, Option<f64>)> {
    let newest = q.iter().rev().find(|f| f.pid == pid)?;
    if newest.at.elapsed() > Duration::from_secs(2) {
        return None;
    }
    let (mut sum, mut n, mut lsum, mut ln) = (0.0, 0u32, 0.0, 0u32);
    for f in q.iter().rev().filter(|f| f.pid == pid) {
        if sum >= 1000.0 {
            break;
        }
        sum += f.ms;
        n += 1;
        if let Some(l) = f.lat {
            lsum += l;
            ln += 1;
        }
    }
    (n > 0 && sum > 0.0).then(|| (n as f64 * 1000.0 / sum, (ln > 0).then(|| lsum / ln as f64)))
}

/// FPS y latencia del proceso en primer plano o, si él no presenta, del hijo que más FPS da.
fn frame_stats() -> (Option<f64>, Option<f64>) {
    let hwnd = unsafe { GetForegroundWindow() };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return (None, None);
    }
    let own = stats_for(&FRAMES.lock().unwrap(), pid);
    let best = own.or_else(|| {
        let kids = children(pid);
        let q = FRAMES.lock().unwrap();
        kids.into_iter()
            .filter_map(|k| stats_for(&q, k))
            .max_by(|a, b| a.0.total_cmp(&b.0))
    });
    match best {
        Some((fps, lat)) => (Some(fps), lat),
        None => (None, None),
    }
}

// ---------------------------------------------------------------- GPU (NVML)

#[repr(C)]
#[derive(Default)]
struct NvmlUtil {
    gpu: u32,
    mem: u32,
}
type NvmlUtilFn = unsafe extern "C" fn(*mut c_void, *mut NvmlUtil) -> i32;

struct Gpu {
    dev: *mut c_void,
    util: NvmlUtilFn,
}

impl Gpu {
    fn open() -> Option<Gpu> {
        unsafe {
            let lib = LoadLibraryW(w!("nvml.dll")).ok()?;
            let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(GetProcAddress(lib, s!("nvmlInit_v2"))?);
            let by_index: unsafe extern "C" fn(u32, *mut *mut c_void) -> i32 =
                std::mem::transmute(GetProcAddress(lib, s!("nvmlDeviceGetHandleByIndex_v2"))?);
            let util: NvmlUtilFn = std::mem::transmute(GetProcAddress(lib, s!("nvmlDeviceGetUtilizationRates"))?);
            if init() != 0 {
                return None;
            }
            let mut dev = std::ptr::null_mut();
            if by_index(0, &mut dev) != 0 {
                return None;
            }
            Some(Gpu { dev, util })
        }
    }
    fn usage(&self) -> Option<u32> {
        let mut u = NvmlUtil::default();
        (unsafe { (self.util)(self.dev, &mut u) } == 0).then_some(u.gpu)
    }
}

// ---------------------------------------------------------------- CPU

struct Cpu {
    last: (u64, u64),
}

impl Cpu {
    fn times() -> (u64, u64) {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe {
            let _ = GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user));
        }
        let v = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        (v(idle), v(kernel) + v(user)) // kernel incluye idle
    }
    fn usage(&mut self) -> f64 {
        let now = Self::times();
        let (di, dt) = (now.0 - self.last.0, now.1 - self.last.1);
        self.last = now;
        if dt == 0 { 0.0 } else { 100.0 * (dt - di) as f64 / dt as f64 }
    }
}

// ---------------------------------------------------------------- dibujo

struct State {
    gpu: Option<Gpu>,
    cpu: Cpu,
}

static mut STATE: Option<State> = None;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Una línea al estilo del overlay de NVIDIA, arriba a la derecha:
/// `FPS 144  |  GPU 97 %  |  CPU 23 %  |  LAT 12.3 ms`
/// Etiquetas en normal, valores en negrita, sin fondo y con sombra suave.
unsafe fn paint(hwnd: HWND, items: &[(&str, String)]) {
    let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
    let px = |v: f32| (v * scale).round() as i32;
    let size = px(15.0);
    let pad = px(3.0);

    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let mk = |weight: i32| {
        CreateFontW(
            -size, 0, 0, 0, weight, 0, 0, 0,
            DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, w!("Segoe UI"),
        )
    };
    let regular = mk(FW_NORMAL.0 as i32);
    let bold = mk(FW_BOLD.0 as i32);
    let old_font = SelectObject(mem, regular.into());

    // Segmentos: (texto, negrita, opacidad)
    let mut segs: Vec<(String, bool, f32)> = Vec::new();
    for (i, (label, value)) in items.iter().enumerate() {
        if i > 0 {
            segs.push(("  |  ".into(), false, 0.55));
        }
        segs.push((format!("{label}  "), false, 0.88));
        segs.push((value.clone(), true, 1.0));
    }
    let measure = |t: &str, b: bool| {
        SelectObject(mem, if b { bold.into() } else { regular.into() });
        let w = wide(t);
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(mem, &w, &mut sz);
        (sz.cx, sz.cy)
    };
    let widths: Vec<(i32, i32)> = segs.iter().map(|s| measure(&s.0, s.1)).collect();
    let text_w: i32 = widths.iter().map(|w| w.0).sum();
    let text_h = widths.iter().map(|w| w.1).max().unwrap_or(size);
    let (w, h) = (text_w + pad * 2, text_h + pad * 2);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let Ok(dib) = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
        SelectObject(mem, old_font);
        let _ = DeleteObject(regular.into());
        let _ = DeleteObject(bold.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        return;
    };
    let old_bmp = SelectObject(mem, dib.into());
    let _ = SetBkMode(mem, TRANSPARENT);
    let _ = SetTextColor(mem, COLORREF(0x00FF_FFFF));
    let mut tone = vec![0.0f32; w as usize];
    let mut x = pad;
    for (seg, (sw, _)) in segs.iter().zip(&widths) {
        SelectObject(mem, if seg.1 { bold.into() } else { regular.into() });
        let _ = TextOutW(mem, x, pad, &wide(&seg.0));
        for t in &mut tone[x as usize..((x + sw) as usize).min(w as usize)] {
            *t = seg.2;
        }
        x += sw;
    }
    let _ = GdiFlush();

    // Cobertura -> texto blanco con su opacidad + sombra (texto desplazado 1 px y engordado).
    let buf = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
    let cov: Vec<f32> = buf.iter().map(|p| (p & 0xFF) as f32 / 255.0).collect();
    let off = px(1.0).max(1);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            let ta = cov[i] * tone[x as usize];
            let mut sh = 0.0f32;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let (sx, sy) = (x - off + dx, y - off + dy);
                    if sx >= 0 && sy >= 0 && sx < w && sy < h {
                        sh = sh.max(cov[(sy * w + sx) as usize]);
                    }
                }
            }
            let sa = sh * 0.6;
            let a = ta + (1.0 - ta) * sa;
            let c = (255.0 * ta) as u32;
            buf[i] = (((a * 255.0) as u32) << 24) | (c << 16) | (c << 8) | c;
        }
    }

    // Arriba a la derecha del monitor principal.
    let margin = px(14.0);
    let screen_w = GetSystemMetrics(SM_CXSCREEN);
    let dst = POINT { x: screen_w - w - margin, y: px(10.0) };
    let size = SIZE { cx: w, cy: h };
    let src = POINT::default();
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let _ = UpdateLayeredWindow(hwnd, Some(screen), Some(&dst), Some(&size), Some(mem), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);

    SelectObject(mem, old_bmp);
    SelectObject(mem, old_font);
    let _ = DeleteObject(dib.into());
    let _ = DeleteObject(regular.into());
    let _ = DeleteObject(bold.into());
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
}

unsafe fn tick(hwnd: HWND) {
    // Alt+R puede estar ocupado (p. ej. por el overlay de NVIDIA): se reintenta.
    if !HOTKEY.load(Ordering::Relaxed) && RegisterHotKey(Some(hwnd), HOTKEY_ID, MOD_ALT | MOD_NOREPEAT, 'R' as u32).is_ok() {
        HOTKEY.store(true, Ordering::Relaxed);
    }
    #[allow(static_mut_refs)]
    let Some(st) = STATE.as_mut() else { return };
    let cpu = st.cpu.usage();
    let gpu = st.gpu.as_ref().and_then(|g| g.usage());
    if !VISIBLE.load(Ordering::Relaxed) {
        return;
    }
    let (fps, lat) = frame_stats();
    let na = || "N/A".to_string();
    let items = [
        ("FPS", fps.map(|v| format!("{:.0}", v)).unwrap_or_else(na)),
        ("GPU", gpu.map(|v| format!("{v} %")).unwrap_or_else(na)),
        ("CPU", format!("{:.0} %", cpu)),
        ("LAT", lat.map(|v| format!("{:.1} ms", v)).unwrap_or_else(na)),
    ];
    paint(hwnd, &items);
    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
}

unsafe fn set_visible(hwnd: HWND, v: bool) {
    VISIBLE.store(v, Ordering::Relaxed);
    let _ = ShowWindow(hwnd, if v { SW_SHOWNOACTIVATE } else { SW_HIDE });
    if v {
        tick(hwnd);
    }
}

unsafe fn tray(hwnd: HWND, add: bool) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: LoadIconW(Some(GetModuleHandleW(None).unwrap().into()), PCWSTR(1 as _)).unwrap_or_default(),
        ..Default::default()
    };
    for (d, s) in nid.szTip.iter_mut().zip("FpsLite (Alt+R)".encode_utf16()) {
        *d = s;
    }
    let _ = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_DELETE }, &nid);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => tick(hwnd),
        WM_HOTKEY => set_visible(hwnd, !VISIBLE.load(Ordering::Relaxed)),
        WM_TRAY if matches!(lp.0 as u32, WM_RBUTTONUP | WM_LBUTTONUP) => {
            let menu = CreatePopupMenu().unwrap();
            let label = if VISIBLE.load(Ordering::Relaxed) { w!("Ocultar\tAlt+R") } else { w!("Mostrar\tAlt+R") };
            let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE, label);
            let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Salir"));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, Some(0), hwnd, None);
            let _ = DestroyMenu(menu);
        }
        WM_COMMAND => match wp.0 & 0xFFFF {
            ID_TOGGLE => set_visible(hwnd, !VISIBLE.load(Ordering::Relaxed)),
            ID_EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        },
        WM_DESTROY => {
            tray(hwnd, false);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

fn main() {
    unsafe {
        // Una sola instancia.
        let _mutex = CreateMutexW(None, true, w!("Local\\FpsLiteSingleton"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);

        std::thread::spawn(presentmon_thread);
        #[allow(static_mut_refs)]
        {
            STATE = Some(State { gpu: Gpu::open(), cpu: Cpu { last: Cpu::times() } });
        }

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let class = w!("FpsLiteOverlay");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class, w!("FpsLite"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None,
        )
        .unwrap();

        tray(hwnd, true);
        SetTimer(Some(hwnd), 1, TICK_MS, None);
        tick(hwnd); // registra Alt+R; empieza oculto

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
