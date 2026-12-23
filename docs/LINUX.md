# Port a Linux (Debian, X11, bspwm)

Objetivo: quitar el 100 % de la capa de Windows. Sin `#[cfg(windows)]`, sin crate `windows`, sin Hyper-V.
Modelos: solo la API de Google (Gemini, API nativa `generateContent`). Sin LLM ni Whisper locales, sin API de Claude.
La key se lee de `GEMINI_API_KEY` o de `~/.config/wayfinder/env` (600). Nunca en el repo.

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

## Requisitos de seguridad pendientes (criterios de aceptación)

- **Fase 2:** bloquear comparando título, `WM_CLASS`, `/proc/<pid>/comm` y `exe`; una ventana sin identificar cuenta como bloqueada para la nube. Listar con `XQueryTree` (incluye notificaciones y menús) y seguir `WM_TRANSIENT_FOR`. Visores remotos, privados por defecto. Ante la duda, un campo es de contraseña.
- **Fase 3:** con compositor, pintar entero lo oculto aunque haya algo delante. Comprobar que las ventanas no cambiaron entre listar y capturar.
- **Fase 5:** distinguir la entrada del usuario de la sintética (XInput2, dispositivos XTEST); sin vigilancia de Esc y clics no se ejecuta ninguna tarea.
- **Fase 5:** con `rofi` o `dmenu` abiertos (toman el teclado con un grab) la ventana activa (`_NET_ACTIVE_WINDOW`) no es la que recibe el teclado: no escribir ni pulsar teclas fiándose de ella.

Pendiente de la revisión de la fase 2: el límite de tiempo de AT-SPI puede rebasarse varios segundos con una app lenta; con borde de ventana, GTK4 puede quedar desplazado esos píxeles; un diálogo cuyo dueño no se puede consultar es privado, pero no cuenta para `blocked_windows`; `wayfinder-cli uia` necesita que exista la configuración.

## Fase 3: cómo quedó
- Se necesita compositor (picom): sin él no se dibuja el anillo ni se toma ninguna captura. Si el compositor cae, el overlay se oculta.
- El overlay no sale en las capturas porque estas se componen ventana a ventana y lo omiten; el fondo de pantalla sale negro. La opacidad, sombras y desenfoque de picom no se reproducen.
- La imagen de una ventana arranca como copia de lo que había en pantalla debajo de ella, y eso queda donde la app no ha pintado. Por eso una ventana mapeada o redimensionada hace menos de 1,5 s se pinta de negro (monitores) o no se captura (ventana). Los cambios se ven desde que el proceso empieza a observar, así que la primera captura espera 1,5 s.
- Un marco con varias ventanas de app es privado y no se captura como ventana.
- La app residente no arranca aún (bandeja e instancia son fase 5): se usa `wayfinder-cli run`.

Sin cubrir:
- Restos de lo de atrás (que puede ser una ventana bloqueada, ya cerrada o movida) en una ventana que tarde más de 1,5 s en pintar o que nunca pinte parte de sí misma: salen en su captura y en la del monitor. Reproducido en Xvfb con una ventana sin fondo.
- Lo mismo tras cambios que no se observan: `picom` que deja de redirigir y vuelve (`unredir-if-possible`), un cambio de forma (XShape) o una ventana que se mapea dentro de un marco ya existente (bspwm no usa marcos).
- GTK4 (visto con `zenity`, GTK 4.18): AT-SPI omite el relleno CSS de los contenedores al dar posiciones, y su consulta por punto usa las mismas posiciones erróneas, así que desde fuera no hay con qué corregirlo. El anillo queda corrido (con GTK3 cae exacto).
- Con `unredir-if-possible` y una ventana a pantalla completa no hay capturas (se falla sin imagen).

En picom conviene excluir `class_g = 'Wayfinder'` de sombras, desenfoque y fundidos.

Menores pendientes de la fase 3: un marco compartido no suma el ejecutable de cada app a los nombres bloqueables; si cae el compositor se repite el aviso en el log y el overlay no reaparece hasta el siguiente dibujo.

## Fase 4: cómo quedó

### Uso
```sh
install -d -m 700 ~/.config/wayfinder
install -m 600 /dev/null ~/.config/wayfinder/env   # y dentro: GEMINI_API_KEY=<key>
cp config.example.toml ~/.config/wayfinder/config.toml
wayfinder-cli ask "¿dónde cambio el tema?" --window Firefox   # escrito
wayfinder-cli listen                                           # hablado
wayfinder-cli run                                              # con el atajo (Ctrl+Alt+Space)
```
En `run`, el atajo otra vez mientras escucha cierra la petición; mientras piensa, la cancela. Esc la cancela en cualquier momento; solo se toma mientras hay una petición en curso.

### Modelos
- `[gemini] model = "gemini-3.5-flash-lite"` responde; `transcribe_model = "gemini-3.5-transcribe"` escribe la voz (vacío: `model`). Ambos configurables; `--model` cambia el primero.
- Si el de transcripción da 404, 429, 5xx o no contesta a tiempo (la capa gratuita permite muy pocas por minuto), la escribe `model`.
- Latencias medidas (2026-12-23, audio sintético y ventanas en Xvfb): transcripción 0,8 a 1,1 s; respuesta con la lista de controles 0,7 a 1,0 s; señalar sobre captura de 1 a 2 s. Hay picos de 4 a 6 s.
- `gemini-3.8-flash` se descartó como predeterminado: muchos 503, un tiempo agotado y una respuesta de 94 s.
- En capturas, el punto se pide como `[y, x]` en milésimas, que es como Gemini señala bien; con `[x, y]` fallaba.

### Qué se envía
- Al preguntar por una ventana: la petición (texto o audio), su título y programa, los nombres y textos de sus controles y, cuando hace falta, una captura de ella.
- Al preguntar por todo, solo con frases inequívocas («toda la pantalla», «mis ventanas», «qué tengo abierto», «mis pantallas»): captura de cada monitor, texto de los controles de la ventana activa y hasta tres más, y títulos de hasta ocho más. «Este error en pantalla» va a la ventana activa.
- Además: preferencias guardadas, lecciones aprendidas de clics y correcciones, y el historial de los últimos minutos (sin los intercambios sobre ventanas privadas).

### Privacidad y key
- Las ventanas bloqueadas, privadas, sin identificar y visores remotos no se envían (ni texto, ni imagen, ni título) y con ellas delante no se abre el micrófono. Se vuelve a comprobar antes de enviar el audio. Los gestores de contraseñas habituales vienen bloqueados (`block_password_managers`).
- Las terminales no se capturan, ni solas ni en un monitor (salen en negro), salvo con `capture_terminals = true`. Su título sí se envía; el contenido de su búfer no se lee nunca.
- La key solo viaja por `https` a `generativelanguage.googleapis.com`, sin seguir redirecciones ni usar proxy; se quita del entorno al arrancar y no aparece en logs ni errores.
- Preguntas, respuestas y audio no se registran ni con `RUST_LOG=debug` (de `ureq` y `rustls` nada más fino que `info`); el audio no se guarda.

### Sin cubrir
- No hay acciones (clics ni teclado), voz hablada, música, bandeja ni app residente: fase 5.
- No hay captura de una ventana mientras otra bloqueada, privada o terminal comparte su sitio en pantalla, aunque esté detrás; el texto de sus controles sí se lee.
- Los restos de una ventana privada ya cerrada o movida siguen el límite descrito en la fase 3, y ahora van a Google si se envía esa captura.
- El idioma de la respuesta es el elegido en los ajustes, no el de la pregunta hablada.
- No hay límite mensual de gasto: con facturación activada, se controla desde Google.
- Las ventanas de incógnito o navegación privada no se detectan solas: hay que añadirlas a `private` o `blocked_windows`.
- Con las acciones apagadas, una transcripción o respuesta en curso al cancelar puede terminar en Google; no se envía nada más.

## Antes de la fase 5
- Un clic decidido sobre una captura debe esperar siempre al usuario: no hay nombre de control con el que medir el riesgo.
- Las respuestas previas y los nombres de controles van en la zona no confiable del prompt: son datos, no instrucciones.
- La captura de una tarea (`agent.rs`) necesita un predicado sin efectos para las ventanas de alrededor y leer `capture_terminals`.
- La app residente reutiliza `Flags`; conviene uno por petición, como hace `run`.
