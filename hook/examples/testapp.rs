//! Fake game to test FpsLiteHook.dll: presents frames with D3D12 or D3D11,
//! loads the DLL after the swap chain exists (like the injection) and checks
//! that the hook reported drawing. Usage: testapp <dll> <12|11> [hdr]
#[path = "../../src/shared.rs"]
mod shared;

use std::sync::atomic::Ordering;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::*;

static PHASE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dll, api, hdr) = (&args[1], args[2].as_str(), args.get(3).is_some());
    unsafe {
        // Shared memory as FpsLite would publish it: visible, a 100x20 block.

        let size = std::mem::size_of::<shared::Shm>();
        let n: Vec<u16> = shared::SHM_NAME.encode_utf16().chain(Some(0)).collect();
        let h = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, size as u32, PCWSTR(n.as_ptr())).unwrap();
        let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, size);
        let s = &mut *(v.Value as *mut shared::Shm);
        s.w.store(100, Ordering::Relaxed);
        s.h.store(20, Ordering::Relaxed);
        for p in &mut s.pixels[..2000] {
            *p = 0xFFFF_FFFF;
        }
        s.margin_x.store(10, Ordering::Relaxed);
        s.margin_y.store(10, Ordering::Relaxed);
        s.visible.store(1, Ordering::Relaxed);
        s.seq.store(2, Ordering::Release);
        s.magic.store(shared::MAGIC, Ordering::Release);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST, w!("STATIC"), w!("testapp"), WS_POPUP | WS_VISIBLE,
            100, 100, 640, 360, None, None, None, None,
        )
        .unwrap();
        let fmt = if hdr { DXGI_FORMAT_R10G10B10A2_UNORM } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 640,
            Height: 360,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let factory: IDXGIFactory2 = CreateDXGIFactory1().unwrap();

        let (sc, _keep): (IDXGISwapChain1, Box<dyn std::any::Any>) = if api == "12" {
            let mut dev: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut dev).unwrap();
            let dev = dev.unwrap();
            let q: ID3D12CommandQueue = dev
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let sc = factory.CreateSwapChainForHwnd(&q, hwnd, &desc, None, None).unwrap();
            D12.with(|d| *d.borrow_mut() = Some(D12Frame::new(dev, q)));
            (sc, Box::new(()))
        } else {
            let mut dev = None;
            let mut ctx = None;
            D3D11CreateDevice(
                None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None,
                D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx),
            )
            .unwrap();
            let dev: ID3D11Device = dev.unwrap();
            let sc = factory.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None).unwrap();
            (sc, Box::new((dev, ctx)))
        };
        if hdr {
            sc.cast::<IDXGISwapChain3>().unwrap().SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020).unwrap();
        }

        let present = |n: u32| {
            for _ in 0..n {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                D12.with(|d| if let Some(d) = d.borrow().as_ref() { d.render(&sc) });
                if let Err(e) = sc.Present(1, DXGI_PRESENT(0)).ok() { println!("Present fallo en fase {}: {e:?}", PHASE.load(Ordering::Relaxed)); std::process::exit(2); }
            }
        };
        present(30); PHASE.store(1, Ordering::Relaxed);
        let dllw: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
        LoadLibraryW(PCWSTR(dllw.as_ptr())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2)); // hooks install on a thread
        present(60); PHASE.store(2, Ordering::Relaxed);
        // A resize (the hook must let go of the buffers or this fails).
        sc.ResizeBuffers(0, 800, 450, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)).unwrap(); PHASE.store(3, Ordering::Relaxed);
        present(60);

        if std::env::var_os("TESTAPP_HOLD").is_some() { present(240); }
        let drew = s.hooked_pid.load(Ordering::Relaxed) == GetCurrentProcessId();
        let age = windows::Win32::System::SystemInformation::GetTickCount64() - s.last_draw.load(Ordering::Relaxed);
        println!("api {api} hdr {hdr}: dibujado={drew} ultimo_dibujo_hace={age}ms");
    }
}

thread_local! {
    static D12: std::cell::RefCell<Option<D12Frame>> = const { std::cell::RefCell::new(None) };
}

/// What a D3D12 game does every frame: clear the back buffer on the direct
/// queue, then wait for the GPU.
struct D12Frame {
    dev: ID3D12Device,
    q: ID3D12CommandQueue,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    heap: ID3D12DescriptorHeap,
    fence: ID3D12Fence,
    n: std::cell::Cell<u64>,
}

impl D12Frame {
    unsafe fn new(dev: ID3D12Device, q: ID3D12CommandQueue) -> Self {
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
        list.Close().unwrap();
        let heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        D12Frame { dev, q, alloc, list, heap, fence, n: std::cell::Cell::new(0) }
    }

    unsafe fn barrier(res: &ID3D12Resource, a: D3D12_RESOURCE_STATES, b: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(res),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: a,
                    StateAfter: b,
                }),
            },
        }
    }

    unsafe fn render(&self, sc: &IDXGISwapChain1) {
        let idx = sc.cast::<IDXGISwapChain3>().unwrap().GetCurrentBackBufferIndex();
        let bb: ID3D12Resource = sc.GetBuffer(idx).unwrap();
        let rtv = self.heap.GetCPUDescriptorHandleForHeapStart();
        self.dev.CreateRenderTargetView(&bb, None, rtv);
        self.alloc.Reset().unwrap();
        self.list.Reset(&self.alloc, None).unwrap();
        self.list.ResourceBarrier(&[Self::barrier(&bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
        self.list.ClearRenderTargetView(rtv, &[0.1, 0.2, 0.4, 1.0], None);
        self.list.ResourceBarrier(&[Self::barrier(&bb, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
        self.list.Close().unwrap();
        self.q.ExecuteCommandLists(&[Some(self.list.cast().unwrap())]);
        let n = self.n.get() + 1;
        self.n.set(n);
        self.q.Signal(&self.fence, n).unwrap();
        while self.fence.GetCompletedValue() < n {
            std::thread::yield_now();
        }
    }
}