//! FpsLiteHook: injected by FpsLite into a fullscreen game. Detours
//! IDXGISwapChain::Present/Present1 and draws FpsLite's overlay line into the
//! back buffer, like RTSS or NVIDIA's overlay, so no window sits on top of the
//! game and DWM keeps independent flip.
//!
//! - D3D11 games: draws with the game's device, isolated with
//!   SwapDeviceContextState so the game's pipeline state is untouched.
//! - D3D12 games: the swap chain's "device" is its command queue; draws through
//!   a D3D11On12 device on that queue.
//! - HDR: scRGB (FP16) and HDR10 (PQ) back buffers are encoded accordingly.
#![allow(non_snake_case, clippy::missing_safety_doc)]

#[path = "../../src/shared.rs"]
mod shared;

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{fence, AtomicPtr, AtomicUsize, Ordering};
use std::sync::Mutex;

use retour::RawDetour;
use shared::*;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D11on12::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::*;

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, DXGI_PRESENT) -> HRESULT;
type Present1Fn = unsafe extern "system" fn(*mut c_void, u32, DXGI_PRESENT, *const DXGI_PRESENT_PARAMETERS) -> HRESULT;
type ResizeFn = unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32) -> HRESULT;
type Resize1Fn =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32, *const u32, *const *mut c_void) -> HRESULT;
type SetCs1Fn = unsafe extern "system" fn(*mut c_void, DXGI_COLOR_SPACE_TYPE) -> HRESULT;

// Trampolines to the original functions (0 = not hooked).
static O_PRESENT: AtomicUsize = AtomicUsize::new(0);
static O_PRESENT1: AtomicUsize = AtomicUsize::new(0);
static O_RESIZE: AtomicUsize = AtomicUsize::new(0);
static O_RESIZE1: AtomicUsize = AtomicUsize::new(0);
static O_SETCS1: AtomicUsize = AtomicUsize::new(0);

/// The game may use its own D3D12Core.dll (Agility SDK) through a device
/// factory: then its ExecuteCommandLists is a different function, hooked
/// lazily from the game's own device (see hook_game_ecl).
static O_ECL2: AtomicUsize = AtomicUsize::new(0);


type EclFn = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);
/// Last direct command queue the game executed on (D3D12 swap chains do not
/// hand out their queue, so it is captured here).
static QUEUE: Mutex<Option<ID3D12CommandQueue>> = Mutex::new(None);
static QUEUE_RAW: AtomicUsize = AtomicUsize::new(0);

static SHM: AtomicPtr<Shm> = AtomicPtr::new(std::ptr::null_mut());
static RENDER: Mutex<Option<Renderer>> = Mutex::new(None);
/// Swap chain whose renderer failed to build: do not retry until it resizes.
static FAILED_SC: AtomicUsize = AtomicUsize::new(0);
/// (swap chain, DXGI_COLOR_SPACE_TYPE) from the last SetColorSpace1.
static COLORSPACE: Mutex<(usize, i32)> = Mutex::new((0, 0));

thread_local! {
    static IN_PRESENT: Cell<bool> = const { Cell::new(false) };
}

const HDR_NITS: f32 = 250.0;

/// Diagnostics in %TEMP%\FpsLiteHook.log (of the game's user).
fn log(msg: &str) {
    use std::io::Write;
    let p = std::env::temp_dir().join("FpsLiteHook.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{}] {msg}", unsafe { GetCurrentProcessId() });
    }
}

trait LogErr<T> {
    fn l(self, line: u32) -> Option<T>;
}
impl<T, E: std::fmt::Debug> LogErr<T> for std::result::Result<T, E> {
    fn l(self, line: u32) -> Option<T> {
        self.map_err(|e| log(&format!("line {line}: {e:?}"))).ok()
    }
}

// ---------------------------------------------------------------- entry

#[no_mangle]
pub extern "system" fn DllMain(_: HINSTANCE, reason: u32, _: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        log("attach");
        // Never do real work under the loader lock.
        std::thread::spawn(|| {
            log("thread start");
            if std::panic::catch_unwind(|| unsafe { install() }).is_err() {
                log("install panicked");
            }
        });
    }
    TRUE
}

unsafe fn install() {
    let mut targets: Vec<(usize, usize, &AtomicUsize)> = Vec::new();
    let hwnd = match CreateWindowExW(
        WINDOW_EX_STYLE(0), w!("STATIC"), w!("FpsLiteHookDummy"), WS_OVERLAPPEDWINDOW,
        0, 0, 64, 64, None, None, None, None,
    ) {
        Ok(h) => h,
        Err(e) => {
            log(&format!("dummy window failed: {e:?}"));
            return;
        }
    };
    log("dummy window ok");
    // Vtable slots of IDXGISwapChain3.
    let mut collect = |sc: &IUnknown, v3: bool| {
        let vt = *(sc.as_raw() as *const *const usize);
        targets.push((*vt.add(8), present_hook as PresentFn as usize, &O_PRESENT));
        targets.push((*vt.add(13), resize_hook as ResizeFn as usize, &O_RESIZE));
        targets.push((*vt.add(22), present1_hook as Present1Fn as usize, &O_PRESENT1));
        if v3 {
            targets.push((*vt.add(38), setcs1_hook as SetCs1Fn as usize, &O_SETCS1));
            targets.push((*vt.add(39), resize1_hook as Resize1Fn as usize, &O_RESIZE1));
        }
    };
    // A D3D11 swap chain is enough: D3D12 swap chains share DXGI's
    // implementation. (A dummy D3D12 swap chain raced with the game's own,
    // because D3D12 devices are per-adapter singletons, and removed the device.)
    if let Some(sc) = dummy_d3d11(hwnd) {
        let v3 = sc.cast::<IDXGISwapChain3>().is_ok();
        collect(&sc.cast().unwrap(), v3);
        log("dummy d3d11 swap chain ok");
    } else {
        log("dummy d3d11 swap chain failed");
    }
    let _ = DestroyWindow(hwnd);
    // No D3D12 device here: D3D12CreateDevice would load the system
    // D3D12Core.dll next to the game's own (Agility SDK), which broke loading
    // in PoE2. ExecuteCommandLists is hooked later from the game's device.

    let mut done: Vec<usize> = Vec::new();
    log(&format!("install: {} targets", targets.len()));
    for (target, detour, orig) in targets {
        if done.contains(&target) || orig.load(Ordering::Relaxed) != 0 {
            continue;
        }
        if let Ok(d) = RawDetour::new(target as *const (), detour as *const ()) {
            if d.enable().is_ok() {
                orig.store(d.trampoline() as *const () as usize, Ordering::SeqCst);
                done.push(target);
                std::mem::forget(d); // keep the detour for the life of the process
            }
        }
    }
    log(&format!("hooks enabled: {}", done.len()));
}

unsafe fn dummy_d3d11(hwnd: HWND) -> Option<IDXGISwapChain> {
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC { Width: 64, Height: 64, Format: DXGI_FORMAT_B8G8R8A8_UNORM, ..Default::default() },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        OutputWindow: hwnd,
        Windowed: TRUE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        ..Default::default()
    };
    let mut sc = None;
    D3D11CreateDeviceAndSwapChain(
        None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None,
        D3D11_SDK_VERSION, Some(&desc), Some(&mut sc), None, None, None,
    )
    .l(line!())?;
    sc
}

// ---------------------------------------------------------------- hooks

unsafe fn orig<T: Copy>(slot: &AtomicUsize) -> T {
    let p = slot.load(Ordering::Acquire);
    std::mem::transmute_copy(&p)
}

unsafe extern "system" fn present_hook(this: *mut c_void, sync: u32, flags: DXGI_PRESENT) -> HRESULT {
    before_present(this, flags);
    let f: PresentFn = orig(&O_PRESENT);
    let r = f(this, sync, flags);
    IN_PRESENT.with(|c| c.set(false));
    r
}

unsafe extern "system" fn present1_hook(
    this: *mut c_void, sync: u32, flags: DXGI_PRESENT, params: *const DXGI_PRESENT_PARAMETERS,
) -> HRESULT {
    before_present(this, flags);
    let f: Present1Fn = orig(&O_PRESENT1);
    let r = f(this, sync, flags, params);
    IN_PRESENT.with(|c| c.set(false));
    r
}

unsafe fn before_present(this: *mut c_void, flags: DXGI_PRESENT) {
    // Present may call Present1 internally (or the reverse): draw only once.
    if IN_PRESENT.with(|c| c.replace(true)) || flags.contains(DXGI_PRESENT_TEST) {
        return;
    }
    let _ = std::panic::catch_unwind(|| overlay(this));
}

unsafe extern "system" fn resize_hook(this: *mut c_void, n: u32, w: u32, h: u32, fmt: DXGI_FORMAT, fl: u32) -> HRESULT {
    release(this);
    let f: ResizeFn = orig(&O_RESIZE);
    f(this, n, w, h, fmt, fl)
}

unsafe extern "system" fn resize1_hook(
    this: *mut c_void, n: u32, w: u32, h: u32, fmt: DXGI_FORMAT, fl: u32, mask: *const u32, queues: *const *mut c_void,
) -> HRESULT {
    release(this);
    let f: Resize1Fn = orig(&O_RESIZE1);
    f(this, n, w, h, fmt, fl, mask, queues)
}

unsafe extern "system" fn setcs1_hook(this: *mut c_void, cs: DXGI_COLOR_SPACE_TYPE) -> HRESULT {
    if let Ok(mut c) = COLORSPACE.lock() {
        *c = (this as usize, cs.0);
    }
    if let Ok(mut r) = RENDER.lock() {
        if let Some(rd) = r.as_mut() {
            if rd.sc == this as usize {
                rd.mode = output_mode(rd.format, cs.0);
            }
        }
    }
    let f: SetCs1Fn = orig(&O_SETCS1);
    f(this, cs)
}

unsafe extern "system" fn ecl_hook2(this: *mut c_void, n: u32, lists: *const *mut c_void) {
    capture_queue(this);
    let f: EclFn = orig(&O_ECL2);
    f(this, n, lists)
}

/// Hooks ExecuteCommandLists of the D3D12 runtime the game really uses, found
/// through the device that owns its back buffer.
unsafe fn hook_game_ecl(sc: &IDXGISwapChain) {
    let addr = (|| -> Option<usize> {
        let bb: ID3D12Resource = sc.GetBuffer(0).l(line!())?;
        let mut dev: Option<ID3D12Device> = None;
        bb.GetDevice(&mut dev).l(line!())?;
        let q: ID3D12CommandQueue = dev?
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .l(line!())?;
        let vt = *(q.as_raw() as *const *const usize);
        Some(*vt.add(10))
    })();
    let Some(addr) = addr else { return };

    match RawDetour::new(addr as *const (), ecl_hook2 as EclFn as *const ()) {
        Ok(d) if d.enable().is_ok() => {
            O_ECL2.store(d.trampoline() as *const () as usize, Ordering::SeqCst);
            std::mem::forget(d);
            log("hooked the game's own ExecuteCommandLists");
        }
        _ => log("could not hook the game's ExecuteCommandLists"),
    }
}

unsafe fn capture_queue(this: *mut c_void) {
    // Called many times per frame: only look closer when the queue changes.
    if QUEUE_RAW.load(Ordering::Relaxed) != this as usize {
        if let Some(q) = ID3D12CommandQueue::from_raw_borrowed(&this) {
            if q.GetDesc().Type == D3D12_COMMAND_LIST_TYPE_DIRECT {
                if let Ok(mut g) = QUEUE.try_lock() {
                    *g = Some(q.clone());
                    QUEUE_RAW.store(this as usize, Ordering::Relaxed);
                    log("captured the game's direct command queue");
                }
            }
        }
    }
}

/// The game is about to resize its buffers: drop every reference we hold to them.
unsafe fn release(this: *mut c_void) {
    if let Ok(mut r) = RENDER.lock() {
        if r.as_ref().is_some_and(|rd| rd.sc == this as usize) {
            if let Some(rd) = r.take() {
                rd.ctx.ClearState();
                rd.ctx.Flush();
            }
        }
    }
    if FAILED_SC.load(Ordering::Relaxed) == this as usize {
        FAILED_SC.store(0, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- shared memory

fn shm() -> Option<&'static Shm> {
    let p = SHM.load(Ordering::Acquire);
    if !p.is_null() {
        return Some(unsafe { &*p });
    }
    // FpsLite may start after the game: retry about once a second.
    static LAST_TRY: AtomicUsize = AtomicUsize::new(0);
    let now = unsafe { GetTickCount64() } as usize;
    if now.wrapping_sub(LAST_TRY.load(Ordering::Relaxed)) < 1000 {
        return None;
    }
    LAST_TRY.store(now, Ordering::Relaxed);
    unsafe {
        let name: Vec<u16> = SHM_NAME.encode_utf16().chain(Some(0)).collect();
        let h = OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, PCWSTR(name.as_ptr())).l(line!())?;
        let view = MapViewOfFile(h, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, std::mem::size_of::<Shm>());
        if view.Value.is_null() {
            return None;
        }
        let s = view.Value as *mut Shm;
        if (*s).magic.load(Ordering::Acquire) != MAGIC {
            let _ = UnmapViewOfFile(view);
            return None;
        }
        SHM.store(s, Ordering::Release);
        Some(&*s)
    }
}

/// Copies the overlay image if it changed since `last_seq`.
fn read_image(s: &Shm, last_seq: u32) -> Option<(u32, u32, u32, Vec<u32>)> {
    let s1 = s.seq.load(Ordering::Acquire);
    if s1 & 1 == 1 || s1 == last_seq {
        return None;
    }
    let (w, h) = (s.w.load(Ordering::Relaxed), s.h.load(Ordering::Relaxed));
    if w == 0 || h == 0 || w as usize > MAX_W || h as usize > MAX_H {
        return None;
    }
    let px = s.pixels[..(w * h) as usize].to_vec();
    fence(Ordering::Acquire);
    (s.seq.load(Ordering::Relaxed) == s1).then_some((s1, w, h, px))
}

// ---------------------------------------------------------------- renderer

enum Backend {
    D11 { rtv: Option<(usize, ID3D11RenderTargetView)>, state: ID3DDeviceContextState },
    D12 { on12: ID3D11On12Device, bufs: Vec<(ID3D11Resource, ID3D11RenderTargetView)> },
}

struct Renderer {
    sc: usize,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    backend: Backend,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    mode: u32,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    tex: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, u32, u32)>,
    pending: Option<(u32, u32, Vec<u32>)>,
    seq: u32,
}

unsafe impl Send for Renderer {}

/// 0 = SDR, 1 = scRGB linear FP16, 2 = HDR10 PQ.
fn output_mode(format: DXGI_FORMAT, cs: i32) -> u32 {
    if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        1
    } else if format == DXGI_FORMAT_R10G10B10A2_UNORM && cs == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 {
        2
    } else {
        0
    }
}

fn typed(f: DXGI_FORMAT) -> DXGI_FORMAT {
    match f {
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        f => f,
    }
}

const HLSL: &str = r#"
cbuffer C : register(b0) { float4 rect; float4 p; };
Texture2D t : register(t0);
SamplerState s : register(s0);
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    float2 uv = float2(id & 1, id >> 1);
    V o;
    o.pos = float4(lerp(rect.x, rect.z, uv.x), lerp(rect.y, rect.w, uv.y), 0, 1);
    o.uv = uv;
    return o;
}
float3 pq(float3 L) {
    const float m1 = 0.1593017578125, m2 = 78.84375, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
    float3 Lp = pow(saturate(L), m1);
    return pow((c1 + c2 * Lp) / (1 + c3 * Lp), m2);
}
float4 ps(V i) : SV_Target {
    float4 c = t.Sample(s, i.uv);           // premultiplied, sRGB-encoded grey
    if (p.x < 0.5) return c;
    float3 un = c.a > 0 ? pow(saturate(c.rgb / c.a), 2.2) : 0;
    if (p.x < 1.5) return float4(un * (p.y / 80.0) * c.a, c.a);
    return float4(pq(un * p.y / 10000.0) * c.a, c.a);
}
"#;

unsafe fn compile(entry: PCSTR, target: PCSTR) -> Option<Vec<u8>> {
    let mut code: Option<ID3DBlob> = None;
    D3DCompile(
        HLSL.as_ptr() as *const c_void, HLSL.len(), PCSTR::null(), None, None, entry, target,
        D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &mut code, None,
    )
    .l(line!())?;
    let b = code?;
    Some(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
}

unsafe fn build(sc_ptr: *mut c_void) -> Option<Renderer> {
    let sc = IDXGISwapChain::from_raw_borrowed(&sc_ptr)?;
    let desc = sc.GetDesc().l(line!())?;
    let format = typed(desc.BufferDesc.Format);
    let (width, height) = (desc.BufferDesc.Width, desc.BufferDesc.Height);

    let (dev, ctx, backend) = if sc.GetDevice::<ID3D11Device>().is_err() {
        let queue = QUEUE.lock().ok()?.clone()?;
        let dev12: ID3D12Device = {
            let mut d: Option<ID3D12Device> = None;
            queue.GetDevice(&mut d).l(line!())?;
            d?
        };        let (mut dev, mut ctx) = (None, None);
        let q: IUnknown = queue.cast().l(line!())?;
        D3D11On12CreateDevice(&dev12, 0, None, Some(&[Some(q)]), 0, Some(&mut dev), Some(&mut ctx), None).l(line!())?;
        let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev?, ctx?);
        let on12: ID3D11On12Device = dev.cast().l(line!())?;
        let mut bufs = Vec::new();
        for i in 0..desc.BufferCount {
            let res12: ID3D12Resource = sc.GetBuffer(i).l(line!())?;
            let flags = D3D11_RESOURCE_FLAGS { BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default() };
            let mut res11: Option<ID3D11Resource> = None;
            on12.CreateWrappedResource(
                &res12, &flags, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_PRESENT, &mut res11,
            )
            .l(line!())?;
            let res11 = res11?;
            let rtv = make_rtv(&dev, &res11, format)?;
            bufs.push((res11, rtv));
        }
        (dev, ctx, Backend::D12 { on12, bufs })
    } else {
        let dev: ID3D11Device = sc.GetDevice().l(line!())?;
        let ctx = dev.GetImmediateContext().l(line!())?;
        let dev1: ID3D11Device1 = dev.cast().l(line!())?;
        let level = [dev.GetFeatureLevel()];
        let mut state = None;
        dev1.CreateDeviceContextState(0, &level, D3D11_SDK_VERSION, &ID3D11Device::IID, None, Some(&mut state))
            .l(line!())?;
        (dev, ctx, Backend::D11 { rtv: None, state: state? })
    };

    let vsb = compile(s!("vs"), s!("vs_4_0"))?;
    let psb = compile(s!("ps"), s!("ps_4_0"))?;
    let mut vs = None;
    dev.CreateVertexShader(&vsb, None, Some(&mut vs)).l(line!())?;
    let mut ps = None;
    dev.CreatePixelShader(&psb, None, Some(&mut ps)).l(line!())?;

    let mut bd = D3D11_BLEND_DESC::default();
    bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: TRUE,
        SrcBlend: D3D11_BLEND_ONE,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_ONE,
        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let mut blend = None;
    dev.CreateBlendState(&bd, Some(&mut blend)).l(line!())?;
    let rd = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        DepthClipEnable: TRUE,
        ..Default::default()
    };
    let mut raster = None;
    dev.CreateRasterizerState(&rd, Some(&mut raster)).l(line!())?;
    let sd = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut sampler = None;
    dev.CreateSamplerState(&sd, Some(&mut sampler)).l(line!())?;
    let cbd = D3D11_BUFFER_DESC {
        ByteWidth: 32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut cb = None;
    dev.CreateBuffer(&cbd, None, Some(&mut cb)).l(line!())?;

    // The game usually sets its color space before we are injected: if we did
    // not see SetColorSpace1, use the monitor's (HDR on means HDR10 output).
    let seen = COLORSPACE.lock().ok().and_then(|c| (c.0 == sc_ptr as usize).then_some(c.1));
    let cs = seen.unwrap_or_else(|| {
        sc.GetContainingOutput()
            .ok()
            .and_then(|o| o.cast::<IDXGIOutput6>().ok())
            .and_then(|o| o.GetDesc1().ok())
            .map(|d| d.ColorSpace.0)
            .unwrap_or(0)
    });
    Some(Renderer {
        sc: sc_ptr as usize,
        dev,
        ctx,
        backend,
        format,
        width,
        height,
        mode: std::env::var("FPSLITE_FORCE_MODE").ok().and_then(|v| v.parse().ok()).unwrap_or(output_mode(format, cs)),
        vs: vs?,
        ps: ps?,
        blend: blend?,
        raster: raster?,
        sampler: sampler?,
        cb: cb?,
        tex: None,
        pending: None,
        seq: 0,
    })
}

unsafe fn make_rtv(dev: &ID3D11Device, res: &ID3D11Resource, format: DXGI_FORMAT) -> Option<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let mut rtv = None;
    dev.CreateRenderTargetView(res, Some(&desc), Some(&mut rtv)).l(line!())?;
    rtv
}

unsafe fn overlay(sc_ptr: *mut c_void) {
    let Some(s) = shm() else { return };
    if s.visible.load(Ordering::Relaxed) == 0 {
        return;
    }
    if FAILED_SC.load(Ordering::Relaxed) == sc_ptr as usize {
        return;
    }
    let Ok(mut guard) = RENDER.lock() else { return };
    if guard.as_ref().is_some_and(|r| r.sc != sc_ptr as usize) {
        // A different swap chain presents now (e.g. the game recreated it).
        if let Some(old) = guard.take() {
            old.ctx.ClearState();
            old.ctx.Flush();
        }
    }
    if guard.is_none() {
        // D3D12: wait until the game's command queue has been captured.
        if QUEUE_RAW.load(Ordering::Relaxed) == 0 {
            let sc = IDXGISwapChain::from_raw_borrowed(&sc_ptr);
            if sc.is_some_and(|sc| sc.GetDevice::<ID3D11Device>().is_err()) {
                static WAIT_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if !WAIT_LOGGED.swap(true, Ordering::Relaxed) {
                    log("present seen (D3D12), waiting for the command queue");
                    hook_game_ecl(sc.unwrap());
                }
                return;
            }
        }
        match build(sc_ptr) {
            Some(r) => {
                let api = if matches!(r.backend, Backend::D12 { .. }) { "D3D12" } else { "D3D11" };
                log(&format!("renderer {api} {}x{} format {} mode {}", r.width, r.height, r.format.0, r.mode));
                *guard = Some(r);
            }
            None => {
                log("renderer build failed");
                FAILED_SC.store(sc_ptr as usize, Ordering::Relaxed);
                return;
            }
        }
    }
    let r = guard.as_mut().unwrap();
    if let Some((seq, w, h, px)) = read_image(s, r.seq) {
        r.seq = seq;
        r.pending = Some((w, h, px));
    }
    if draw(r, sc_ptr, s).is_some() {
        s.hooked_pid.store(GetCurrentProcessId(), Ordering::Relaxed);
        s.last_draw.store(GetTickCount64(), Ordering::Relaxed);
    }
}

unsafe fn upload(r: &mut Renderer) -> Option<()> {
    let Some((w, h, px)) = r.pending.take() else { return Some(()) };
    if !r.tex.as_ref().is_some_and(|t| t.2 == w && t.3 == h) {
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut tex = None;
        r.dev.CreateTexture2D(&td, None, Some(&mut tex)).l(line!())?;
        let tex = tex?;
        let mut srv = None;
        r.dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).l(line!())?;
        r.tex = Some((tex, srv?, w, h));
    }
    let (tex, ..) = r.tex.as_ref()?;
    r.ctx.UpdateSubresource(tex, 0, None, px.as_ptr() as *const c_void, w * 4, 0);
    Some(())
}

static VERIFIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe fn read_px(r: &Renderer, res: &ID3D11Resource, x: u32, y: u32) -> Option<u32> {
    let td = D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: r.format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut st = None;
    r.dev.CreateTexture2D(&td, None, Some(&mut st)).l(line!())?;
    let st = st?;
    let bx = D3D11_BOX { left: x, top: y, front: 0, right: x + 1, bottom: y + 1, back: 1 };
    r.ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, res, 0, Some(&bx));
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    r.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).l(line!())?;
    let v = *(m.pData as *const u32);
    r.ctx.Unmap(&st, 0);
    Some(v)
}

unsafe fn draw(r: &mut Renderer, sc_ptr: *mut c_void, s: &Shm) -> Option<()> {
    let sc = IDXGISwapChain::from_raw_borrowed(&sc_ptr)?;

    // Target for this frame, and (D3D11) the game's state to restore after.
    let mut prev_state: Option<ID3DDeviceContextState> = None;
    let mut wrapped: Option<ID3D11Resource> = None;
    let rtv = match &mut r.backend {
        Backend::D12 { on12, bufs } => {
            let idx = sc.cast::<IDXGISwapChain3>().l(line!())?.GetCurrentBackBufferIndex() as usize;
            let (res, rtv) = bufs.get(idx)?;
            on12.AcquireWrappedResources(&[Some(res.clone())]);
            wrapped = Some(res.clone());
            rtv.clone()
        }
        Backend::D11 { rtv, state } => {
            let bb: ID3D11Texture2D = sc.GetBuffer(0).l(line!())?;
            let key = bb.as_raw() as usize;
            if rtv.as_ref().map(|r| r.0) != Some(key) {
                *rtv = Some((key, make_rtv(&r.dev, &bb.cast().l(line!())?, r.format)?));
            }
            let ctx1: ID3D11DeviceContext1 = r.ctx.cast().l(line!())?;
            ctx1.SwapDeviceContextState(&*state, Some(&mut prev_state));
            rtv.as_ref()?.1.clone()
        }
    };

    let ok = (|| -> Option<()> {
        upload(r)?;
        let (_, srv, w, h) = r.tex.as_ref()?;
        let (bw, bh) = (r.width as f32, r.height as f32);
        let x = bw - *w as f32 - s.margin_x.load(Ordering::Relaxed) as f32;
        let y = s.margin_y.load(Ordering::Relaxed) as f32;
        let cb: [f32; 8] = [
            x / bw * 2.0 - 1.0,
            1.0 - y / bh * 2.0,
            (x + *w as f32) / bw * 2.0 - 1.0,
            1.0 - (y + *h as f32) / bh * 2.0,
            r.mode as f32,
            HDR_NITS,
            0.0,
            0.0,
        ];
        let ctx = &r.ctx;
        ctx.UpdateSubresource(&r.cb, 0, None, cb.as_ptr() as *const c_void, 0, 0);
        ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: bw, Height: bh, MaxDepth: 1.0, ..Default::default() }]));
        ctx.RSSetState(&r.raster);
        ctx.OMSetBlendState(&r.blend, None, 0xFFFF_FFFF);
        ctx.OMSetDepthStencilState(None, 0);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        ctx.VSSetShader(&r.vs, None);
        ctx.VSSetConstantBuffers(0, Some(&[Some(r.cb.clone())]));
        ctx.PSSetShader(&r.ps, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(r.cb.clone())]));
        ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
        ctx.PSSetSamplers(0, Some(&[Some(r.sampler.clone())]));
        ctx.Draw(4, 0);
        // Test aid: read back two pixels (overlay centre, background) once.
        if std::env::var_os("FPSLITE_VERIFY").is_some() && !VERIFIED.swap(true, Ordering::Relaxed) {
            let res = rtv.GetResource().l(line!())?;
            let a = read_px(r, &res, (x + *w as f32 / 2.0) as u32, (y + *h as f32 / 2.0) as u32);
            let b = read_px(r, &res, 5, r.height - 5);
            log(&format!("verify mode {} overlay={a:08X?} background={b:08X?}", r.mode));
        }
        Some(())
    })();

    match &r.backend {
        Backend::D12 { on12, .. } => {
            r.ctx.OMSetRenderTargets(None, None);
            on12.ReleaseWrappedResources(&[wrapped]);
            r.ctx.Flush();
        }
        Backend::D11 { .. } => {
            let ctx1: ID3D11DeviceContext1 = r.ctx.cast().l(line!())?;
            r.ctx.OMSetRenderTargets(None, None);
            ctx1.SwapDeviceContextState(prev_state.as_ref(), None);
        }
    }
    ok
}
