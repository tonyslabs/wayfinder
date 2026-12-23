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

## Fase 3: cómo quedó
- Se necesita compositor (picom): sin él no se dibuja el anillo ni se toma ninguna captura. Si el compositor cae, el overlay se oculta.
- El overlay no sale en las capturas porque estas se componen ventana a ventana y lo omiten; el fondo de pantalla sale negro. La opacidad, sombras y desenfoque de picom no se reproducen.
- La imagen de una ventana arranca como copia de lo que había en pantalla debajo de ella, y eso queda donde la app no ha pintado. Por eso una ventana mapeada o redimensionada hace menos de 1,5 s se pinta de negro (monitores) o no se captura (ventana). Los cambios se ven desde que el proceso empieza a observar, así que la primera captura espera 1,5 s.
- Un marco con varias ventanas de app es privado y no se captura como ventana.
- La app residente no arranca aún (bandeja e instancia son fase 5): los atajos se prueban con `wayfinder-cli hotkey`.

Sin cubrir:
- Restos de lo de atrás (que puede ser una ventana bloqueada, ya cerrada o movida) en una ventana que tarde más de 1,5 s en pintar o que nunca pinte parte de sí misma: salen en su captura y en la del monitor. Reproducido en Xvfb con una ventana sin fondo.
- Lo mismo tras cambios que no se observan: `picom` que deja de redirigir y vuelve (`unredir-if-possible`), un cambio de forma (XShape) o una ventana que se mapea dentro de un marco ya existente (bspwm no usa marcos).
- GTK4 (visto con `zenity`, GTK 4.18): AT-SPI omite el relleno CSS de los contenedores al dar posiciones, y su consulta por punto usa las mismas posiciones erróneas, así que desde fuera no hay con qué corregirlo. El anillo queda corrido (con GTK3 cae exacto).
- Con `unredir-if-possible` y una ventana a pantalla completa no hay capturas (se falla sin imagen).

En picom conviene excluir `class_g = 'Wayfinder'` de sombras, desenfoque y fundidos.

Menores pendientes de la fase 3: un marco compartido no suma el ejecutable de cada app a los nombres bloqueables; si cae el compositor se repite el aviso en el log y el overlay no reaparece hasta el siguiente dibujo.
