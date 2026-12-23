# Port a Linux (Debian, X11, bspwm)

Objetivo: quitar el 100 % de la capa de Windows. Sin `#[cfg(windows)]`, sin crate `windows`, sin Hyper-V.
Modelos: solo la API de Google (Gemini, endpoint compatible con OpenAI). Sin LLM ni Whisper locales, sin API de Claude.
La key se lee de `GEMINI_API_KEY` (`~/.config/wayfinder/env`, 600). Nunca en el repo.

## Fases
1. Compila y pasan los tests en Linux. Fuera guest/VM, instalador y recursos de Windows. La capa de escritorio queda como funciones que devuelven error "aún no en Linux".
2. Ventanas (EWMH) y lectura de controles (AT-SPI).
3. Captura (XComposite), anillo y textos (X11 ARGB, clics pasan con XShape), hotkey.
4. Gemini como modelo; transcripción de voz con Gemini; fuera llama.cpp, whisper.cpp y Claude.
5. Acciones (AT-SPI, XTEST), música (MPRIS), voz hablada, bandeja, ajustes, autoarranque.

## Compilar
`libasound2-dev` y, al ejecutar, `unzip`; sin root: `PKG_CONFIG_PATH=~/.local/opt/wayfinder-deps/root/usr/lib/x86_64-linux-gnu/pkgconfig`.

## Reglas
La puerta de seguridad se conserva: pasos con riesgo esperan el clic del usuario, nunca se escribe en campos de contraseña y `blocked_windows` no se lee.

## Requisitos de seguridad pendientes (criterios de aceptación)

- **Fase 2:** bloquear comparando título, `WM_CLASS`, `/proc/<pid>/comm` y `exe`; una ventana sin identificar cuenta como bloqueada para la nube. Listar con `XQueryTree` (incluye notificaciones y menús) y seguir `WM_TRANSIENT_FOR`. Visores remotos, privados por defecto. Ante la duda, un campo es de contraseña.
- **Fase 3:** con compositor, pintar entero lo oculto aunque haya algo delante. Comprobar que las ventanas no cambiaron entre listar y capturar.
- **Fase 4:** la key solo viaja a `generativelanguage.googleapis.com` y por `https`; no la heredan los procesos hijos.
- **Fase 5:** distinguir la entrada del usuario de la sintética (XInput2, dispositivos XTEST); sin vigilancia de Esc y clics no se ejecuta ninguna tarea.
- **Fase 5:** con `rofi` o `dmenu` abiertos (toman el teclado con un grab) la ventana activa (`_NET_ACTIVE_WINDOW`) no es la que recibe el teclado: no escribir ni pulsar teclas fiándose de ella.

Pendiente de la revisión de la fase 2: el límite de tiempo de AT-SPI puede rebasarse varios segundos con una app lenta; con borde de ventana, GTK4 puede quedar desplazado esos píxeles; un diálogo cuyo dueño no se puede consultar es privado, pero no cuenta para `blocked_windows`; `wayfinder-cli uia` necesita que exista la configuración.
