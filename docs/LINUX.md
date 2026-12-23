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
`libasound2-dev`; sin root: `PKG_CONFIG_PATH=~/.local/opt/wayfinder-deps/root/usr/lib/x86_64-linux-gnu/pkgconfig`.

## Reglas
La puerta de seguridad se conserva: pasos con riesgo esperan el clic del usuario, nunca se escribe en campos de contraseña y `blocked_windows` no se lee.
