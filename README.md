# FpsLite

Overlay mínimo para Windows que muestra FPS, uso de GPU, uso de CPU y latencia en una sola línea. Se parece al overlay de rendimiento de NVIDIA, pero ocupa unos 38 MB de memoria en vez de unos 400 MB.

```
FPS 144  |  GPU 97 %  |  CPU 23 %  |  LAT 12.3 ms
```

## Cómo funciona

Los FPS y la latencia los mide PresentMon, de Intel, que lee los eventos de presentación de fotogramas de Windows (ETW). No se inyecta en los juegos, así que no choca con los antitrampas. La latencia es el tiempo desde que el juego empieza un fotograma hasta que llega a la pantalla (`MsCPUBusy + MsUntilDisplayed`).

El uso de GPU sale de NVML, la librería que instala el driver de NVIDIA, y el de CPU de `GetSystemTimes`.

Se mide la ventana que tienes delante. Si esa ventana no dibuja por sí misma, como pasa con los navegadores, se usan sus procesos hijos. El overlay es una ventana en capas, siempre encima y transparente a los clics, que se redibuja dos veces por segundo.

## Requisitos

- Windows 10 u 11.
- Una gráfica NVIDIA para el uso de GPU. Sin ella sale N/A.
- `PresentMon.exe` en la misma carpeta que `FpsLite.exe`. Descarga la versión de consola (`PresentMon-x.y.z-x64.exe`) desde las [releases de PresentMon](https://github.com/GameTechDev/PresentMon/releases) y renómbrala.
- Permisos de administrador, porque PresentMon los necesita para leer los eventos ETW. Sin ellos, FPS y LAT salen como N/A.

## Uso

Alt+R muestra u oculta el overlay, que empieza oculto. Para cerrarlo, usa Salir en el icono de la bandeja.

Para que arranque con Windows sin pedir permisos cada vez, crea una tarea programada que se ejecute al iniciar sesión con privilegios elevados:

```powershell
$exe = "$env:LOCALAPPDATA\Programs\FpsLite\FpsLite.exe"
$user = "$env:USERDOMAIN\$env:USERNAME"
Register-ScheduledTask -TaskName FpsLite `
  -Action (New-ScheduledTaskAction -Execute $exe) `
  -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $user) `
  -Principal (New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest) `
  -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0)
```

El overlay de NVIDIA también usa Alt+R. Si lo tienes, desactívalo en la NVIDIA App, en Ajustes > Funciones > Superposición de NVIDIA.

## Compilar

```
cargo build --release
```

## Limitaciones

No se ve encima de juegos en pantalla completa exclusiva. Sí se ve en ventana sin bordes, que es lo que usan casi todos los juegos actuales. Solo aparece en el monitor principal.

## Licencia

MIT. PresentMon es de Intel y tiene su propia licencia, también MIT.
