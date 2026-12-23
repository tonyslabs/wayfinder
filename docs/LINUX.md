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
- Voz hablada, música y bandeja: fase 5b.
- No hay captura de una ventana mientras otra bloqueada, privada o terminal comparte su sitio en pantalla, aunque esté detrás; el texto de sus controles sí se lee.
- Los restos de una ventana privada ya cerrada o movida siguen el límite descrito en la fase 3, y ahora van a Google si se envía esa captura.
- El idioma de la respuesta es el elegido en los ajustes, no el de la pregunta hablada.
- No hay límite mensual de gasto: con facturación activada, se controla desde Google.
- Las ventanas de incógnito o navegación privada no se detectan solas: hay que añadirlas a `private` o `blocked_windows`.
- Una transcripción o respuesta en curso al cancelar puede terminar en Google; no se envía nada más.

## Fase 5a: cómo quedó

### Uso
```sh
wayfinder-cli do "escribe Ana en el campo Nombre" --window Brave
wayfinder-cli run          # Ctrl+Alt+Space y «hazlo …»; `do_hotkey` hace la tarea sin decirlo
wayfinder                  # residente, sin bandeja; `wayfinder --quit` lo cierra
```
Durante una tarea: Esc la cancela; un clic, la rueda, mover el ratón o una tecla la pausan; el atajo la reanuda. Solo actúa si la petición empieza por «hazlo» / "do it" o llega por `do_hotkey`; todo lo demás señala o explica (también «enséñame…»; el ajuste «obey» ya no tiene efecto). Lo hablado se muestra antes de hacerlo: ahí mover el ratón no cuenta, pero un clic o una tecla sí pausan.

### Puerta de seguridad
- Sin vigilancia de teclado y ratón (XInput2 raw) no se ejecuta nada, y se comprueba antes de cada paso.
- Cuenta como sintético todo dispositivo esclavo que sea XTEST, sin `Device Node` o virtual en sysfs. Lo sintético pausa, pero nunca confirma.
- Un paso con riesgo solo lo confirma un clic físico sobre el control o la tecla física, pasados 400 ms. No hay confirmación por voz.
- Todo clic decidido sobre una captura espera al usuario.
- Sin overlay visible (compositor) no se actúa.
- Enter sin confirmar solo en el buscador recién escrito y que conserva el foco.
- Una URL, dominio o correo que no esté literal en la petición, y arrastrar archivos, esperan un clic del usuario y luego lo hace Wayfinder. `javascript:`, `data:`, `file:` y `vbscript:` no se escriben.
- Pegar espera al usuario salvo que la petición lo pida. En terminales tampoco se hace clic ni scroll.
- La tecla de confirmación debe llevar los mismos modificadores, y el clic caer en la ventana de la tarea.
- Si el usuario toca teclado o botones a mitad de un paso, la tarea se pausa. Con SIGTERM/SIGINT se sueltan teclas y botones y se restauran el keymap y Bloq Mayús.
- Dos procesos de Wayfinder no envían a la vez.
- Antes de cada acción se releen ventana (título, sitio, proceso, bloqueo) y control, y se comprueba que nada lo tape.
- No se escribe en campos de contraseña, terminales ni visores remotos; no se pulsa Super; con el teclado tomado (rofi, dmenu) no se envía nada.
- Las apps se abren desde su `.desktop`, sin shell; las de apagar, cerrar sesión o desinstalar se dejan al usuario.

### Sin cubrir
- La entrada física solo se prueba como función: en Xvfb todo es XTEST. Falta probar en el equipo real que un clic y una tecla propios confirmen.
- Un remapeador basado en uinput (keyd, kmonad) cuenta como programa: con él no se puede confirmar con tecla.
- La pantalla bloqueada no se notifica a la app residente. `--quit` usa SIGTERM.
- Sin bandeja no hay aviso visual de que la residente está activa, ni ajustes.
- El modelo puede dar por hecha una tarea que la ventana no permite (visto: «pestaña nueva» en una app sin pestañas pulsa Ctrl+T y dice «hecho»).
- La app residente reutiliza un solo `Flags` entre peticiones; `run` usa uno por petición.

Pruebas: `tests/act.rs` monta su propio Xvfb, bspwm, picom y D-Bus (no usa el `DISPLAY` heredado).

Antes de activar la confirmación por voz (5b): no preguntar por un Enter cuyo campo de búsqueda no se pudo leer, y el segundo «sí» (tras Shift o el nombre) debe revalidar campo y foco como el primero.
