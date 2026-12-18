# FpsLite

A tiny performance overlay for Windows that shows FPS, GPU usage, CPU usage and latency on a single line, styled after NVIDIA's performance overlay.

```
FPS 144  |  GPU 97 %  |  CPU 23 %  |  LAT 12.3 ms
```

## Why

I liked NVIDIA's in-game performance overlay but not what it costs. On my PC the NVIDIA Overlay runs as five Chromium (CEF) processes using about 410 MB of RAM, and it brings recording, filters and a whole UI I never open, when I only wanted the line of numbers.

FpsLite draws that line with a single 270 KB executable written in Rust against plain Win32, and leaves the frame measurement to Intel's PresentMon. Together they use about 38 MB, redraw twice per second, and run at below-normal priority so the game gets the CPU first.

## How it works

FPS and latency come from Intel's PresentMon, which reads the frame presentation events that Windows already records (ETW). Nothing is injected into the game, so it doesn't conflict with anti-cheat. Latency is the time from when the game starts a frame until it reaches the screen (`MsCPUBusy + MsUntilDisplayed`), close to what NVIDIA calls render latency.

GPU usage comes from NVML, the library installed by the NVIDIA driver. CPU usage comes from `GetSystemTimes`.

FpsLite measures whichever window is in the foreground. If that window doesn't draw itself, as with web browsers, it uses that process's children instead. The overlay is a click-through, always-on-top layered window.

## Requirements

- Windows 10 or 11.
- An NVIDIA GPU for the GPU reading. Without one it shows N/A.
- `PresentMon.exe` in the same folder as `FpsLite.exe`. Download the console build (`PresentMon-x.y.z-x64.exe`) from the [PresentMon releases](https://github.com/GameTechDev/PresentMon/releases) and rename it.
- Administrator rights, because PresentMon needs them to read ETW events. Without them FPS and LAT show N/A.

## Usage

Alt+R shows or hides the overlay, which starts hidden. To quit, right-click the tray icon and choose "Salir" (the menu is in Spanish).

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
```

## Limitations

It doesn't show on top of games in exclusive fullscreen, only in borderless windowed mode, which is what most current games use. It only appears on the primary monitor.

## License

MIT. PresentMon belongs to Intel and has its own license, also MIT.
