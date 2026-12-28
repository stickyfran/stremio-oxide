# Roadmap Técnico — Auto-sincronización de Subtítulos Externos con Embebidos

> **Estado:** Propuesta de arquitectura (Fase 5 — diseño previo a implementación).
> **Objetivo:** Sincronizar automáticamente un subtítulo externo en otro idioma (por ejemplo, español descargado de OpenSubtitles) usando los timestamps de una pista de subtítulos embebida del propio video (por ejemplo, inglés en el MKV/MP4) como referencia temporal, sin depender de traducción ni coincidencia léxica.

---

## 1. Estado actual en `stremio-oxide`

A partir de `app/src/mpv_integration.rs` y `playback-mpv/src/actor.rs`, ya contamos con piezas clave:

- **Detección de pistas de subtítulos embebidas y externas**: `playback_mpv::SubtitleTrack` expone `id`, `title`, `language`, `codec`, `selected`, `external: bool` y `source_url: Option<String>`.
- **Carga de subtítulos externos**: `SessionState` registra subtítulos de addons (`ExternalSubtitle`) y los inyecta en `FileLoaded` mediante `PlaybackCommand::AddSubtitle { url, title, language }`.
- **Control de desfase (offset)**: `PlaybackCommand::SetSubtitleDelay(i64)` ajusta la propiedad `sub-delay` de `libmpv` en tiempo real y persiste en `stream_state.subtitle_delay`.
- **UI del reproductor**: `app/ui/pages/player.slint` ya tiene menú de subtítulos, ajuste manual de delay (`subtitle-delay-seconds`) y barra de estado (`player_status_message`).

**Qué falta hoy:**
- Extraer o muestrear las marcas de tiempo (cues) de una pista de subtítulos embebida de texto (`subrip`/`srt`, `ass`/`ssa`, `webvtt`, `mov_text`) mientras el video está cargado o descargado.
- Un motor de alineación temporal (offset lineal y/o estiramiento por FPS) entre la lista de intervalos del subtítulo de referencia (embebido) y el subtítulo objetivo (externo).
- Flujo UX para disparar la sincronización, previsualizar el offset calculado y deshacerlo con un click.

---

## 2. Comparación de enfoques técnicos

### 2.1 Algoritmo de alineación (independiente del idioma)

Dado que el subtítulo embebido y el externo están en idiomas distintos, la alineación se apoya exclusivamente en la **actividad de diálogo en el tiempo** (intervalos `[start_ms, end_ms]`):

1. **Correlación cruzada de envolvente binaria / por bloques (offset constante Δt)**:
   - Discretizar ambos subtítulos en una grilla temporal (ej. pasos de 50 ms o 100 ms): `1` si hay diálogo activo, `0` si hay silencio.
   - Calcular la correlación cruzada (o votación de diferencias `start_ref - start_ext` con histograma/RANSAC en ventana ±60 s).
   - **Pros:** Muy rápido (< 5 ms en Rust puro), sin dependencias externas, resuelve ~85–90 % de los casos reales (offset fijo por intro distinta o corte WEB-DL vs BluRay).
   - **Contras:** No corrige *drift* progresivo por distinto framerate (23.976 vs 25 fps) ni cortes intermedios (comerciales).

2. **Alineación afín (offset Δt + factor de escala α para FPS)**:
   - Evaluar un conjunto acotado de factores de framerate conocidos (`1.0`, `25.0/23.976`, `23.976/25.0`, `24.0/23.976`, `23.976/24.0`) y elegir el par `(α, Δt)` que maximice el solapamiento (IoU / F1 de intervalos).
   - **Pros:** Resuelve tanto desfase constante como drift PAL↔NTSC en < 20 ms en Rust puro.
   - **Contras:** Para aplicar `α != 1.0`, no basta con `sub-delay`: hay que reescribir un archivo `.srt`/`.ass` temporal re-escalado y cargarlo en `mpv` como subtítulo externo.

3. **Alineación no lineal por bloques (estilo `alass` — *split penalty* / programación dinámica)**:
   - Permite detectar cortes de comerciales o escenas agregadas/recortadas aplicando múltiples offsets por tramo.
   - **Pros:** Máxima precisión en releases con cortes intermedios.
   - **Contras:** Mayor complejidad de implementación y requiere obligatoriamente reescribir el subtítulo en disco (no basta `sub-delay`).

### 2.2 Rust puro vs. sidecar externo (`ffsubsync` / `alass`)

| Criterio | Motor en Rust puro (crate interno) | Sidecar externo (`alass` / `ffsubsync`) |
|---|---|---|
| Distribución multiplataforma (Win/Linux/macOS) | Sin binarios extra, cero fricción | Empaquetar binarios por OS/arch (o Python para `ffsubsync`) |
| Velocidad y memoria | < 20 ms, pocos KB de RAM | Arrancar proceso + IPC |
| Mantenimiento | Control total en workspace Rust | Dependencia de terceros y licencias |
| Fallback a audio (VAD) cuando no hay sub embebido | Más complejo en MVP (fase futura) | `ffsubsync` soporta VAD con WebRTC/ffmpeg |

**Decisión recomendada:** Implementar el alineador de timestamps **en Rust puro** dentro de un crate dedicado (ej. `subtitle-sync`), reservando un sidecar opcional solo si en el futuro se busca sincronización por audio (VAD) cuando el video no trae subtítulos embebidos.

---

## 3. Extracción de subtítulos embebidos y limitaciones

### 3.1 Estrategias según el origen del video

1. **Archivo local / descargado (`file://` o ruta local)**:
   - Lectura directa del contenedor MKV (`matroska-demuxer` en Rust puro) o MP4 (`mp4` / átomos `tx3g`), o invocación ligera de `ffmpeg`/`libavformat` si ya está disponible.
   - Ventaja: extrae todos los cues de la pista embebida en < 200 ms.

2. **Streams HTTP / Debrid / Torrent (donde descargar el archivo entero NO es viable)**:
   - **Estrategia A — Muestreo en vivo vía `libmpv` (cero descargas extra):**
     - `mpv` ya demuxea los paquetes de subtítulos alrededor de la posición actual (y dentro del buffer `demuxer-readahead-secs`).
     - Mediante una pista secundaria temporal o script Lua/propiedades (`sub-text`, `sub-start`, `sub-end`) se pueden recolectar 5–15 cues consecutivos durante los primeros segundos de diálogo, suficiente para estimar un **offset constante Δt** con alta confianza.
   - **Estrategia B — Lectura parcial por HTTP Range (MKV `Cues` + primeros/medios clusters):**
     - En archivos MKV servidos con soporte `Range`, se puede leer la cabecera + índice `Tracks` + muestras de 2–3 clusters distribuidos (inicio, mitad, final) para detectar tanto offset como drift de FPS sin bajar el archivo completo.
   - **Limitación en Torrent P2P:** buscar clusters lejanos (mitad/final) forzaría al motor P2P a priorizar piezas lejanas y podría causar buffering; por eso, en streams P2P conviene limitarse a **Estrategia A** (cues ya en caché/reproducción).

### 3.2 Subtítulos basados en imagen (PGS / VobSub / DVB)

- Las pistas `hdmv_pgs_subtitle` (BluRay) y `dvd_subtitle` (VobSub) **no contienen texto**, pero **sí contienen timestamps de presentación (PTS)** de cada bitmap.
- En el **MVP**, filtrar y priorizar pistas de texto (`subrip`, `ass`, `ssa`, `webvtt`, `mov_text`).
- Si solo existen pistas de imagen (PGS/VobSub), informar en la UI que el video no tiene subtítulos de texto embebidos (y en una fase posterior aprovechar solo sus PTS de aparición/desaparición como bloques de actividad sin OCR).

---

## 4. Flujo UX propuesto

1. **Detección automática de elegibilidad:**
   - Cuando el usuario selecciona un subtítulo externo y el video posee al menos una pista embebida de texto compatible, habilitar el botón **"Auto-sincronizar"** dentro del menú de subtítulos de `player.slint`.
2. **Ejecución no bloqueante:**
   - Mostrar estado breve: *"Sincronizando con subtítulo embebido (EN)…"*.
   - Al terminar, aplicar el ajuste y mostrar un toast/banner accionable:
     - Ejemplo: *"Sincronizado: +1.85 s (confianza alta)"* con botón **"Deshacer"** (restaura el `sub-delay` / pista previa al instante).
3. **Baja confianza:**
   - Si el puntaje de correlación queda debajo del umbral mínimo (ej. < 0.35), no aplicar a ciegas: ofrecer *"Offset estimado: +2.4 s (confianza baja) — [Aplicar] [Cancelar]"*.

---

## 5. Casos borde críticos

| Caso borde | Riesgo | Mitigación |
|---|---|---|
| **Títulos, créditos y carteles (ASS/signs)** | Generan ruido de micro-cues falsos en anime/películas | Filtrar cues < 300 ms, estilos `Sign`/`Title`/`OP`/`ED` o líneas posicionadas (`\pos`, `\move`) antes de alinear |
| **Intros recortadas / "Previously on..."** | Desfase distinto en los primeros 2–3 minutos vs. el resto | Excluir o ponderar menos los primeros 90 s; usar RANSAC / mediana robusta en vez de promedio |
| **Comerciales / cortes intermedios** | Un offset único falla tras el corte | Fase 2: alineación por tramos (programación dinámica estilo `alass`) generando `.srt` temporal |
| **FPS distinto (23.976 vs 25 fps)** | El subtítulo se corre progresivamente (~2.5 min en 1 hora) | Fase 2: probar ratios estándar de FPS y reescribir `.srt` temporal re-escalado |
| **Subtítulo externo sin descargar aún** | URL HTTP externa lenta o caída | Descargar y parsear el `.srt`/`.vtt`/`.ass` en memoria (con caché local temporal) antes de correr el alineador |
| **Cambio de stream o episodio** | Queda un delay viejo aplicado al nuevo archivo | Resetear el estado de auto-sync en cada `FileLoaded` con nueva `generation` |

---

## 6. Recomendación final — MVP incremental y estimación

### MVP (Fase A — Esfuerzo bajo / Riesgo bajo, ~2–3 días)
- Crear crate `subtitle-sync` en Rust puro con parser ligero de `SRT`/`WebVTT`/`ASS` y estimador robusto de **offset lineal Δt** (histograma + verificación IoU + puntaje de confianza).
- Soportar archivos locales/descargados (extracción rápida de pistas de texto MKV) + muestreo en vivo vía `mpv` para streams HTTP/debrid/torrent.
- Aplicar el offset directamente con el comando existente `PlaybackCommand::SetSubtitleDelay`.
- Botón **"Auto-sincronizar"** + botón **"Deshacer"** en el menú de subtítulos de `player.slint`.

### Iteración 2 (Fase B — Esfuerzo medio / Riesgo medio, ~3–5 días)
- Detección automática de **drift de FPS** (23.976 ↔ 25 ↔ 24) y generación de archivo `.srt` temporal sincronizado en caché para cargarlo en `mpv`.
- Soporte de muestreo parcial HTTP Range en MKV para debrid/HTTP directos.

### Iteración 3 (Fase C — Esfuerzo medio-alto, opcional)
- Alineación no lineal por bloques (estilo `alass`) para cortes de comerciales/versiones extendidas y soporte de timestamps PTS de subtítulos PGS/VobSub sin OCR.
