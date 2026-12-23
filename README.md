# Wayfinder para Linux

Fork de [CrisLottz/wayfinder](https://github.com/CrisLottz/wayfinder), un agente de voz para el escritorio de Windows creado por **Cris Lottz**. Esta versión lo lleva a **Debian con X11 y bspwm** y usa la **API de Gemini** de Google.

> **En desarrollo. Todavía no se puede usar.**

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
- [ ] Lectura de ventanas y controles
- [ ] Capturas, anillo en pantalla y atajos
- [ ] Gemini para el modelo y la voz
- [ ] Acciones, música, voz hablada y bandeja

El plan detallado está en `docs/LINUX.md`.

## Privacidad

Al funcionar, el audio de tus peticiones y lo que haya en pantalla se enviarán a Google.

## Licencia

MIT, la misma del original. Copyright (c) 2026 CrisLottz; ver [LICENSE](LICENSE).
