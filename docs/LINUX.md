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
Durante una tarea: Esc la cancela; un clic, la rueda, mover el ratón o una tecla la pausan (salvo mientras te toca a ti, ver «Avisos que te tocan»); el atajo la reanuda. Solo actúa si la petición empieza por «hazlo» / "do it" o llega por `do_hotkey`; todo lo demás señala o explica (también «enséñame…»; el ajuste «obey» ya no tiene efecto). Lo hablado se muestra antes de hacerlo: ahí mover el ratón no cuenta, pero un clic o una tecla sí pausan.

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

## Tareas: cualquier ventana, avisos y voz (2026-12-23)

### Sin depender del foco
- La tarea recibe hasta 20 ventanas, también las de `_NET_CLIENT_LIST` que están en otros escritorios, y puede ir a ellas con `switch` (`_NET_ACTIVE_WINDOW`; bspwm cambia de escritorio con `ignore_ewmh_focus false`). Bloqueadas y privadas tampoco se listan estando ocultas.
- Puede empezar con una terminal delante o con el escritorio vacío: ahí no se lee ni se hace nada, solo `switch`, `open` u `overview`. Con `capture_terminals = true` la imagen de una terminal sí puede enviarse (la de esa ventana y las de los monitores); nunca se escribe en ella.
- «Escritorio vacío» es solo cuando el foco está en la raíz. Si no se sabe quién tiene el teclado (error de X, foco `None` o `PointerRoot`, foco sin resolver), o hay en pantalla un diálogo de contraseña (`pinentry`, `ssh-askpass`, `gcr-prompter`, polkit), no se abre el micrófono. Tampoco si en el escritorio vacío se ve una ventana bloqueada, privada o sin identificar.
- **Dato que se envía a Google:** si los títulos no bastan, el modelo pide `overview` y recibe una captura de cada monitor, con las ventanas bloqueadas, privadas, sin identificar y terminales en negro (el mismo camino que «¿qué tengo abierto?»). Se avisa en pantalla, como mucho 2 veces por tarea (sin contar las que interrumpas) y nunca en lecciones; desde esas capturas solo se admite `switch`, `open`, terminar o parar.

### Avisos que te tocan (`wait_user`)
- Cookies, inicio de sesión, captcha, permisos u otro: el modelo solo elige la categoría y el texto es de Wayfinder. Espera hasta 5 minutos; tus clics y teclas ahí no pausan ni confirman nada. Esc cancela; el atajo significa «ya está, sigue». Como mucho 5 veces por tarea, y solo desde una ventana en la que se puede actuar.
- Sigue cuando el control que señaló el modelo ya no está y llevas 2 s quieto. Sin control señalado, además tienes que haber tocado algo: que cambie solo el título o el contenido no basta. En inicio de sesión y captcha, la quietud nunca basta: hace falta que desaparezca el control señalado (y el campo de contraseña) o el atajo.
- Si el aviso se va sin que toques nada, el historial dice que desapareció, no que lo resolviste.
- Después de un `wait_user`, los botones de iniciar sesión o continuar cuentan como paso con riesgo salvo que tu petición los nombre.
- Las pausas y los pasos con riesgo también esperan 5 minutos.
- Paso con riesgo y eliges otra cosa: si en 6 s el control desaparece y la ventana sigue delante con el mismo título, la tarea replanifica sin dar el paso por hecho; si no, se para. Tu clic en otra cosa nunca cuenta como sí.

### Sin cubrir
- En un inicio de sesión de dos pasos (correo y luego código), la tarea puede seguir a los 2 s de quietud y leer el código a medio escribir; el campo de contraseña solo se reconoce por su nombre.
- Aceptar un aviso antes de que Wayfinder pida el `wait_user` deja la tarea en pausa: no se reanuda sola, porque no hay forma segura de distinguirlo de que hayas tomado el control. Di «sigue».
- La pregunta del paso con riesgo sigue en pantalla hasta tu clic aunque el control desaparezca solo.
- Que un control «ya no esté» no distingue entre que rechazaste el aviso y que la página cambió sin cambiar de título.
- Las ventanas de incógnito de otros escritorios aparecen con su título como las demás, salvo que estén en `private` o `blocked_windows`.
- Un diálogo de contraseña de otro programa que capture el teclado sin tener el foco no se reconoce.
- Una ventana de otro escritorio no se puede leer ni capturar hasta ir a ella. Las ocultas con `bspc node -g hidden` se listan pero no vienen al frente.
- `wait_user` y los pasos con riesgo se prueban en `tests/act/tasks.rs` con un modelo simulado y entrada XTEST: falta la mano real.

### Modelo de los pasos
- `[gemini] do_model` (vacío: `model`). Ante 404, 429, 5xx o 20 s sin respuesta contesta `model`, sin reintentar antes, y `do_model` descansa 60 s.

### Voz
- Con un micrófono en un solo canal de una interfaz (USB Audio CODEC), el canal vacío se descarta si queda 6 dB por debajo del otro (sin contar su componente continua ni chasquidos); antes se promediaban y la voz perdía 6 dB.
- Voz baja: se amplifica hasta 24 dB hacia -20 dBFS, solo si está 10 dB sobre el fondo, sin saturar. El umbral mínimo de voz bajó de -50 a -55 dBFS, el fin de frase pasó de 0,9 a 1,3 s de silencio y se guardan 0,5 s antes de la primera sílaba.
- El log dice por petición el micrófono, nivel de voz, fondo y nivel de cada canal en dBFS. `wayfinder-cli listen --keep archivo.wav` guarda lo grabado (16 kHz mono, antes de amplificar, 0600) y muestra lo entendido.
- Sin probar con el micrófono real.
