# Wayfinder para Linux

Fork de [CrisLottz/wayfinder](https://github.com/CrisLottz/wayfinder), un agente de voz para el escritorio de Windows creado por **Cris Lottz**. Esta versión lo lleva a **Debian con X11 y bspwm** y usa la **API de Gemini** de Google.

> **En desarrollo.** Señala, responde y ya hace tareas (clics y teclado) desde la terminal; aún sin bandeja ni voz hablada.

## La idea

Llamarlo por su nombre o con una tecla, pedirle algo en español o inglés y que señale en pantalla dónde está, responda sobre lo que se ve o lo haga.

## Qué cambia respecto al original

| Original | Este fork |
| --- | --- |
| Windows 10 y 11 | Debian, X11, bspwm |
| UI Automation | AT-SPI |
| llama.cpp, Whisper local y, opcional, Claude | API de Gemini |
| Máquinas virtuales Hyper-V | Sin soporte |

## Estado

- [x] Compila y pasa los tests en Linux
- [x] Lectura de ventanas y controles
- [x] Capturas, anillo en pantalla y atajos
- [x] Gemini como único modelo y para transcribir la voz
- [x] Acciones (solo con «hazlo» o su atajo) con puerta de riesgo y app residente sin bandeja
- [ ] Música, voz hablada, bandeja, ajustes y autoarranque

El plan detallado está en `docs/LINUX.md`.

## Probarlo

Necesita X11, un compositor (picom), AT-SPI, `libasound2-dev` para compilar y una [key de Gemini](https://aistudio.google.com/apikey).

```sh
install -d -m 700 ~/.config/wayfinder
install -m 600 /dev/null ~/.config/wayfinder/env   # y dentro: GEMINI_API_KEY=<key>
cp config.example.toml ~/.config/wayfinder/config.toml
cargo run --release --bin wayfinder-cli -- run     # pulsa Ctrl+Alt+Space y pregunta
cargo run --release --bin wayfinder-cli -- do "abre una pestaña nueva" --window Firefox
```

En `picom.conf`, excluye el overlay de sombras, desenfoque y fundidos (si ya tienes esas listas, añade la condición):

```
shadow-exclude = [ "class_g = 'Wayfinder'" ];
blur-background-exclude = [ "class_g = 'Wayfinder'" ];
fade-exclude = [ "class_g = 'Wayfinder'" ];
```

Una tarea no depende de la ventana que tengas delante: busca la que hace falta (aunque esté en otro escritorio) o abre la app. Ante un aviso de cookies, un inicio de sesión o un captcha te dice qué hacer y espera hasta cinco minutos: sigue cuando lo resuelves, o al pulsar el atajo. Si no te entiende bien, `wayfinder-cli listen --keep prueba.wav` guarda lo grabado y muestra lo que entendió.

Más órdenes y límites en `docs/LINUX.md`.

## Privacidad

Se envían a Google:

- el audio de cada petición hablada;
- de la ventana por la que preguntas: su título, los nombres y textos de sus controles y, si hace falta, una captura;
- si preguntas por todo («¿qué tengo abierto?», «toda la pantalla», «mis ventanas»): una captura de cada monitor, el texto de hasta cuatro ventanas y los títulos de hasta ocho más;
- al hacer una tarea: la petición, la ventana en la que trabaja (como arriba), los títulos de hasta veinte ventanas abiertas (también de otros escritorios) y, si con eso no sabe dónde está lo que pides, una captura de cada monitor;
- tus preferencias guardadas, lo aprendido de tus clics y correcciones, y las preguntas y respuestas de los últimos minutos.

Las ventanas bloqueadas, privadas o sin identificar y los visores remotos no se envían (en las capturas de monitor salen en negro); los gestores de contraseñas habituales vienen bloqueados. Las terminales no se capturan salvo que actives `capture_terminals`. En la capa gratuita, Google puede usar lo que envíes para mejorar sus productos.

## Licencia

MIT, la misma del original. Copyright (c) 2026 CrisLottz; ver [LICENSE](LICENSE).
