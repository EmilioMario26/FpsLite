# FpsLite

A tiny performance overlay for Windows that shows FPS, GPU usage, CPU usage and latency on a single line, styled after NVIDIA's performance overlay.

```
FPS 144  |  GPU 97 %  |  CPU 23 %  |  LAT 12.3 ms
```

## Why

I liked NVIDIA's in-game performance overlay but not what it costs. On my PC the NVIDIA Overlay runs as five Chromium (CEF) processes using about 410 MB of RAM, and it brings recording, filters and a whole UI I never open, when I only wanted the line of numbers.

FpsLite draws that line with a single 270 KB executable written in Rust against plain Win32, and leaves the frame measurement to Intel's PresentMon. Together they use about 38 MB, redraw once per second, and run at below-normal priority so the game gets the CPU first.

## How it works

FPS and latency come from Intel's PresentMon, which reads the frame presentation events Windows already records (ETW). Latency is the time from when the game starts a frame until it reaches the screen (`MsCPUBusy + MsUntilDisplayed`), close to what NVIDIA calls render latency.

GPU usage comes from NVML, the library installed with the NVIDIA driver. CPU usage comes from `GetSystemTimes`.

FpsLite measures whichever window is in the foreground. If that window doesn't draw itself, as with web browsers, it uses the process's children instead.

Over the desktop and ordinary windows, the line is a click-through, always-on-top layered window. A window on top of a fullscreen game usually makes Windows compose the game with the desktop, which costs it the direct path to the display and shows up as stutter and extra latency. So when the foreground window covers its monitor and presents frames, FpsLite loads `FpsLiteHook.dll` into the game and hides its own window. As RivaTuner and NVIDIA's overlay do, the hook intercepts the game's `Present` call and draws the line into each frame just before it is shown. FpsLite still renders the line and passes it through shared memory, and the hook copies it onto the back buffer. This works with Direct3D 11 and Direct3D 12 (through D3D11On12), including games that ship their own D3D12 runtime, and with scRGB and HDR10 back buffers.
## Requirements

- Windows 10 or 11.
- An NVIDIA GPU for the GPU reading. Without one it shows N/A.
- `FpsLiteHook.dll` in the same folder as `FpsLite.exe` for the in-game overlay. Without it, FpsLite always uses the layered window.
- `PresentMon.exe` in the same folder as `FpsLite.exe`. Download the console build (`PresentMon-x.y.z-x64.exe`) from the [PresentMon releases](https://github.com/GameTechDev/PresentMon/releases) and rename it.
- Administrator rights, because PresentMon needs them to read ETW events. Without them FPS and LAT show N/A.

## Usage

Alt+R shows or hides the overlay, which starts hidden. There is no tray icon; to quit, end FpsLite.exe in Task Manager.

To start it with Windows without a UAC prompt every time, register a scheduled task that runs at logon with highest privileges:

```powershell
$exe = "$env:LOCALAPPDATA\Programs\FpsLite\FpsLite.exe"
$user = "$env:USERDOMAIN\$env:USERNAME"
Register-ScheduledTask -TaskName FpsLite `
  -Action (New-ScheduledTaskAction -Execute $exe) `
  -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $user) `
  -Principal (New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest) `
  -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0)
```

NVIDIA's overlay also uses Alt+R. If you have it, turn it off in the NVIDIA App under Settings > Features > NVIDIA Overlay.

## Building

```
cargo build --release
cargo build --release --manifest-path hook/Cargo.toml
```

The second command builds `FpsLiteHook.dll`. Copy it next to `FpsLite.exe`. `hook/examples/testapp.rs` is a minimal D3D11/D3D12 "game" for testing the hook: `cargo run --release --manifest-path hook/Cargo.toml --example testapp -- <path to FpsLiteHook.dll> 12`.

## Anti-cheat

Cheats also load DLLs into games, so some anti-cheat systems block overlays that work this way, and an online game could treat it as tampering with the client. Use it at your own risk. FpsLite only loads the hook when the overlay is visible over a window that fills its monitor, so keeping the overlay hidden in a game keeps the hook out of it.

## Limitations

The in-game overlay supports Direct3D 11 and 12 only; Vulkan and OpenGL games get the layered window. The overlay only appears on the primary monitor. Once the hook is in a game it stays until the game exits, so close the game before replacing `FpsLiteHook.dll`.
## License

MIT. PresentMon belongs to Intel and has its own license, also MIT.
