//! Native screen recording driven by the compositor itself.
//!
//! A composed frame is rendered once more offscreen and piped as raw RGBA to
//! `ffmpeg`, which encodes H.264 into an MKV file. Frames carry wall-clock
//! timestamps (VFR): when the screen is static nothing is encoded, and a slow
//! encoder can never block the compositor — the pipe is drained by a separate
//! thread. Nothing depends on `wlr-screencopy` or a portal, so recording works
//! the same on the DRM and nested `winit` backends.
//!
//! Nagrywanie ekranu po stronie kompozytora. Klatka jest renderowana poza
//! ekranem i wysyłana jako surowe RGBA do `ffmpeg`, który koduje H.264 do MKV.
//! Klatki mają znaczniki czasu z zegara (VFR): statyczny ekran nic nie kosztuje,
//! a wolny enkoder nie blokuje kompozytora — rurę opróżnia osobny wątek.

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            gles::GlesTexture, Color32F, ExportMem, ImportAll, ImportMem, Offscreen, Renderer,
        },
    },
    output::Output,
    utils::{Physical, Rectangle, Size},
};

use crate::{
    render::OutputRenderElements,
    screenshot::capture_rgba_into,
    wm::{rounded::AsGlesRenderer, WindowRenderElement},
};

/// Default cap on how many frames per second we capture.
///
/// The encoder receives frames with wall-clock timestamps (VFR), so this is
/// only a capture cap. On a display whose refresh is not a multiple of the cap
/// the compositor would take frames on uneven retrace boundaries (2 or 3
/// vblanks apart), which looks like judder; [`recording_fps`] prefers a divisor
/// of the refresh rate. `LUNA_RECORD_FPS` (5–60) overrides the choice.
///
/// Domyślny limit przechwytywania klatek. Enkoder dostaje znaczniki czasu
/// (VFR), więc to tylko limit. [`recording_fps`] wybiera dzielnik odświeżania,
/// żeby klatki wypadały równo; `LUNA_RECORD_FPS` (5–60) wymusza swoją wartość.
pub const FPS: u32 = 30;

/// Effective capture cap: environment override or a divisor of the refresh.
///
/// The rawvideo demuxer quantizes wall-clock timestamps to its frame rate, so
/// upstream we set `-framerate 1000` for 1 ms precision. Here we pick a rate
/// that lands on vblank boundaries: 75 Hz → 25 fps, 60 Hz → 30 fps, 144 Hz →
/// 24 fps. Without this, frames alternate 2/3 retraces apart and the video
/// visibly stutters even though the timestamps are correct.
fn recording_fps(output: &Output) -> u32 {
    if let Some(fps) = std::env::var("LUNA_RECORD_FPS")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|fps| (5..=60).contains(fps))
    {
        return fps;
    }
    let refresh = (output.current_mode().map(|mode| mode.refresh).unwrap_or(0) / 1000) as u32;
    fps_divisor(refresh).unwrap_or(FPS)
}

/// Largest 20–30 fps value that evenly divides `refresh_hz`.
///
/// Największy klatkaż 20–30 fps dzielący `refresh_hz` bez reszty.
fn fps_divisor(refresh_hz: u32) -> Option<u32> {
    if !(20..=240).contains(&refresh_hz) {
        return None;
    }
    (20..=30).rev().find(|fps| refresh_hz % fps == 0)
}

/// File through which the shell learns that a recording is running.
///
/// Plik, z którego powłoka dowiaduje się o trwającym nagraniu.
pub const STATE_FILE: &str = "luna-record.state";

/// Where the state file lives (`$XDG_RUNTIME_DIR/luna-record.state`).
///
/// Ścieżka pliku stanu (`$XDG_RUNTIME_DIR/luna-record.state`).
pub fn state_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|runtime| PathBuf::from(runtime).join(STATE_FILE))
}

/// Directory where finished recordings are written.
///
/// Katalog, do którego trafiają gotowe nagrania.
fn target_dir() -> PathBuf {
    let dir = std::env::var_os("XDG_VIDEOS_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join("Videos"))
        })
        .unwrap_or_else(std::env::temp_dir);
    if fs::create_dir_all(&dir).is_err() {
        let uid = fs::metadata("/proc/self")
            .map(|metadata| {
                use std::os::unix::fs::MetadataExt;
                metadata.uid()
            })
            .unwrap_or(0);
        let fallback = std::env::temp_dir().join(format!("luna-recordings-{uid}"));
        let _ = fs::create_dir_all(&fallback);
        let _ = fs::set_permissions(&fallback, fs::Permissions::from_mode(0o700));
        return fallback;
    }
    dir
}

/// Fresh output path for a recording.
///
/// Nowa, unikalna ścieżka pliku nagrania.
fn next_path() -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    target_dir().join(format!("Screenrecording_{millis}_{sequence}.mkv"))
}

/// Offset of the recording region, clamped to the output.
///
/// Rozmiar obszaru nagrania przycięty do wyjścia.
fn region_size(size: (i32, i32), crop: Option<Rectangle<i32, Physical>>) -> Option<(i32, i32)> {
    let (ow, oh) = size;
    match crop {
        None => (ow > 0 && oh > 0).then_some((ow, oh)),
        Some(c) => {
            let x0 = c.loc.x.max(0).min(ow);
            let y0 = c.loc.y.max(0).min(oh);
            let x1 = c.loc.x.saturating_add(c.size.w).clamp(0, ow);
            let y1 = c.loc.y.saturating_add(c.size.h).clamp(0, oh);
            ((x1 - x0) > 0 && (y1 - y0) > 0).then_some((x1 - x0, y1 - y0))
        }
    }
}

/// Crops or pads a frame to the encoder's fixed size.
///
/// The output can change size mid-recording (winit window resize, DRM mode
/// switch). The encoder's raw stream cannot, so we keep its original size and
/// crop/pad frames to fit instead of aborting the recording.
///
/// Przycina lub dopełnia klatkę do stałego rozmiaru enkodera. Wyjście może
/// zmienić rozmiar w trakcie nagrania (resize okna winit, zmiana trybu DRM),
/// a surowy strumień nie może — dlatego zachowujemy pierwotny rozmiar
/// i przycinamy/dopełniamy klatki zamiast przerywać nagranie.
fn fit_frame(data: &[u8], src_w: usize, src_h: usize, width: usize, height: usize) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 4];
    // Padding must be opaque black, not transparent.
    //
    // Dopełnienie ma być nieprzezroczyste, nie przezroczyste.
    for pixel in out.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    let copy_w = width.min(src_w);
    let copy_h = height.min(src_h);
    for row in 0..copy_h {
        let dst = row * width * 4;
        let src = row * src_w * 4;
        out[dst..dst + copy_w * 4].copy_from_slice(&data[src..src + copy_w * 4]);
    }
    out
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// Shared frame hand-off between the compositor and the encoder writer.
///
/// Only the newest frame is kept: if the encoder cannot keep up, intermediate
/// frames are dropped instead of blocking the compositor. Timestamps are taken
/// by ffmpeg when it reads a frame, so the file keeps real-time pacing without
/// encoding duplicates.
///
/// Współdzielona przekazówka klatek między kompozytorem a wątkiem enkodera.
/// Trzymana jest tylko najnowsza klatka — jeśli enkoder nie nadąża, klatki
/// pośrednie są gubione, a kompozytor nigdy nie czeka na zapis.
#[derive(Debug)]
struct FrameClock {
    latest: Mutex<Option<Vec<u8>>>,
    stop: AtomicBool,
    frames: AtomicU64,
}

impl FrameClock {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            stop: AtomicBool::new(false),
            frames: AtomicU64::new(0),
        }
    }

    /// Replaces the pending frame; older pending data is not needed.
    fn publish(&self, frame: Vec<u8>) {
        if let Ok(mut slot) = self.latest.lock() {
            *slot = Some(frame);
        }
    }

    fn take(&self) -> Option<Vec<u8>> {
        self.latest.lock().ok().and_then(|mut slot| slot.take())
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// Dedicated thread that pipes frames into ffmpeg.
///
/// Encoding can be slower than capture; keeping the pipe out of the render
/// loop is what keeps the desktop responsive while recording.
///
/// Osobny wątek wysyła klatki do `ffmpeg`. Kodowanie bywa wolniejsze od
/// przechwytywania — trzymanie rury poza pętlą rysowania utrzymuje płynność
/// całej sesji.
fn spawn_writer(mut stdin: ChildStdin, clock: Arc<FrameClock>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        // Keep the last frame so stopping can stamp the end of the recording;
        // otherwise an idle tail would be cut off in a VFR file.
        //
        // Trzymamy ostatnią klatkę, żeby stop mógł przypieczętować koniec
        // nagrania — inaczej bezczynny ogon zostałby ucięty w pliku VFR.
        let mut current: Option<Vec<u8>> = None;
        loop {
            if let Some(frame) = clock.take() {
                if stdin.write_all(&frame).is_err() {
                    break;
                }
                clock.frames.fetch_add(1, Ordering::Relaxed);
                current = Some(frame);
                continue;
            }
            if clock.stopping() {
                if let Some(frame) = current.as_ref() {
                    let _ = stdin.write_all(frame);
                    clock.frames.fetch_add(1, Ordering::Relaxed);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    })
}

/// A running recording: encoder process, audio capture and frame pacing.
///
/// Trwające nagranie: proces enkodera, przechwytywanie audio i rytm klatek.
#[derive(Debug)]
pub struct Recorder {
    /// Output being recorded.
    pub output: String,
    /// Final file the recording will be renamed/muxed to.
    pub path: PathBuf,
    /// Region in the output's physical pixels (`None` = whole output).
    pub crop: Option<Rectangle<i32, Physical>>,
    /// Encoder frame size (even).
    width: usize,
    height: usize,
    /// Wall-clock start (ms since the epoch) for the shell's timer.
    started_ms: u128,
    /// Capture pacing: earliest instant of the next frame.
    next_frame: Instant,
    /// Capture cap (frames per second).
    fps: u32,
    audio: bool,
    /// Hand-off to the writer thread.
    clock: Arc<FrameClock>,
    writer: Option<JoinHandle<()>>,
    child: Option<Child>,
    stderr: Option<JoinHandle<String>>,
    audio_child: Option<Child>,
    audio_path: Option<PathBuf>,
    temp_path: PathBuf,
    failed: Option<String>,
    /// Reused offscreen buffer (allocating one per frame is expensive).
    target: Option<GlesTexture>,
    /// Physical size `target` was created for.
    target_size: (i32, i32),
    /// Size-change warning was already logged once.
    size_warned: bool,
}

impl Recorder {
    /// Starts recording `output` (optionally cropped) to a new MKV file.
    ///
    /// Uruchamia nagrywanie `output` (opcjonalnie przyciętego) do nowego MKV.
    pub fn start(
        output: &Output,
        crop: Option<Rectangle<i32, Physical>>,
        audio: bool,
    ) -> Result<Self, String> {
        let mode = output
            .current_mode()
            .ok_or_else(|| "wyjście nie ma bieżącego trybu".to_owned())?;
        let (src_w, src_h) = region_size((mode.size.w, mode.size.h), crop)
            .ok_or_else(|| "pusty obszar nagrywania".to_owned())?;
        let width = (src_w & !1) as usize;
        let height = (src_h & !1) as usize;
        if width == 0 || height == 0 {
            return Err("obszar nagrywania jest za mały".to_owned());
        }

        if !ffmpeg_has_libx264() {
            return Err("ffmpeg nie ma enkodera libx264 (zainstaluj ffmpeg z H.264)".to_owned());
        }

        let path = next_path();
        let temp_path = path.with_extension("part.mkv");
        let fps = recording_fps(output);
        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                &format!("{width}x{height}"),
                // 1 ms time base for `-use_wallclock_as_timestamps`; the default
                // 25 fps quantizes every timestamp to 40 ms, which judders.
                //
                // Baza czasu 1 ms dla znaczników z zegara; domyślne 25 fps
                // zaokrągla je do 40 ms i powoduje drgania obrazu.
                "-framerate",
                "1000",
                // Timestamps come from the wall clock: static screens produce no
                // frames at all instead of thousands of encoded duplicates.
                //
                // Znaczniki czasu bierzemy z zegara: statyczny ekran nie generuje
                // klatek, więc nie kodujemy tysięcy duplikatów.
                "-use_wallclock_as_timestamps",
                "1",
                "-i",
                "pipe:0",
                "-an",
                "-c:v",
                "libx264",
                // `ultrafast` + zero latency is several times cheaper than
                // `veryfast`; screen content stays readable at CRF 26.
                //
                // `ultrafast` jest kilkukrotnie tańszy niż `veryfast`.
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-crf",
                "26",
                "-pix_fmt",
                "yuv420p",
                "-fps_mode",
                "vfr",
            ])
            .arg(&temp_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("nie można uruchomić ffmpeg: {err}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "ffmpeg nie oddał strumienia wejściowego".to_owned())?;

        // stderr is drained on a thread; otherwise a chatty ffmpeg could block
        // on a full pipe and freeze the compositor's render loop.
        //
        // stderr czytamy w wątku; inaczej gadatliwy ffmpeg zablokowałby się na
        // pełnej rurze i zamroził pętlę rysowania kompozytora.
        let stderr = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
        });

        let (audio_child, audio_path, audio_ok) = if audio {
            match start_audio(&path) {
                Ok((child, path)) => (Some(child), Some(path), true),
                Err(err) => {
                    tracing::warn!(%err, "nagrywanie bez audio");
                    (None, None, false)
                }
            }
        } else {
            (None, None, false)
        };

        let started = Instant::now();
        let clock = Arc::new(FrameClock::new());
        let writer = spawn_writer(stdin, Arc::clone(&clock));
        let recorder = Self {
            output: output.name().to_owned(),
            path,
            crop,
            width,
            height,
            started_ms: unix_millis(),
            next_frame: started,
            fps,
            audio: audio_ok,
            clock,
            writer: Some(writer),
            child: Some(child),
            stderr,
            audio_child,
            audio_path,
            temp_path,
            failed: None,
            target: None,
            target_size: (0, 0),
            size_warned: false,
        };
        recorder.write_state();
        Ok(recorder)
    }

    /// True when the next frame should be captured right now.
    ///
    /// Prawda, gdy nadszedł czas na kolejną klatkę.
    pub fn due(&self) -> bool {
        self.failed.is_none() && Instant::now() >= self.next_frame
    }

    /// Renders the current frame offscreen and pushes it to the encoder.
    ///
    /// Renderuje bieżącą klatkę poza ekranem i wysyła ją do enkodera.
    pub fn capture_frame<R>(
        &mut self,
        renderer: &mut R,
        output: &Output,
        elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
        clear_color: Color32F,
        flip_readback: bool,
    ) where
        R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
        R::TextureId: Clone + Send + 'static,
    {
        if !self.due() {
            return;
        }
        let Some(mode) = output.current_mode() else {
            self.fail("wyjście nie ma bieżącego trybu");
            return;
        };
        let size = (mode.size.w, mode.size.h);
        if self.target.is_none() || self.target_size != size {
            match renderer.create_buffer(Fourcc::Abgr8888, Size::from(size)) {
                Ok(target) => {
                    self.target = Some(target);
                    self.target_size = size;
                }
                Err(err) => {
                    self.fail(&format!("nie można utworzyć bufora nagrania: {err}"));
                    return;
                }
            }
        }
        let Some(target) = self.target.as_mut() else {
            return;
        };
        let frame = match capture_rgba_into(
            renderer,
            target,
            output,
            elements,
            clear_color,
            flip_readback,
            self.crop,
        ) {
            Ok(frame) => frame,
            Err(err) => {
                self.fail(&err);
                return;
            }
        };

        let fw = frame.width as usize;
        let fh = frame.height as usize;
        let data = if fw == self.width && fh == self.height {
            frame.rgba
        } else {
            if !self.size_warned {
                self.size_warned = true;
                tracing::warn!(
                    "rozmiar wyjścia zmienił się w trakcie nagrania ({}x{} → {}x{}); dopasowuję klatki",
                    self.width, self.height, fw, fh
                );
            }
            fit_frame(&frame.rgba, fw, fh, self.width, self.height)
        };

        // The writer thread does the blocking pipe write; the render loop only
        // swaps the newest frame in. If encoding falls behind, older frames are
        // coalesced instead of blocking the compositor.
        //
        // Zapis do rury robi wątek piszący; pętla rysowania tylko podmienia
        // najnowszą klatkę. Gdy enkoder nie nadąża, starsze klatki są scalane
        // zamiast blokować kompozytor.
        self.clock.publish(data);
        // Advance on a fixed grid: `now + interval` would add the capture cost
        // to every period and silently lower the rate (and break vblank
        // alignment). If we fell a whole period behind, restart the grid.
        //
        // Przesuwamy na stałej siatce: `now + interval` doliczałby czas
        // przechwytywania do każdego okresu i obniżał klatkaż. Gdy spadniemy
        // o cały okres, siatkę zaczynamy od nowa.
        let interval = Duration::from_secs_f64(1.0 / self.fps.max(1) as f64);
        self.next_frame += interval;
        let now = Instant::now();
        if self.next_frame <= now {
            self.next_frame = now + interval;
        }
    }

    /// Marks the recording as failed and tells the shell.
    fn fail(&mut self, err: &str) {
        tracing::warn!(%err, "nagrywanie przerwane");
        let _ = notify_shell(&format!("record\terror\t{err}"));
        let _ = self.remove_state();
        self.failed = Some(err.to_owned());
    }

    /// Stops the recording and finalizes the file in the background.
    ///
    /// Zatrzymuje nagrywanie i finalizuje plik w tle.
    pub fn stop(mut self) {
        let _ = self.remove_state();
        // Tell the writer to flush the pending frame and close the pipe.
        self.clock.stop.store(true, Ordering::Relaxed);
        let clock = Arc::clone(&self.clock);
        let writer = self.writer.take();
        let Some(child) = self.child.take() else {
            if let Some(mut audio) = self.audio_child.take() {
                let _ = audio.kill();
                let _ = audio.wait();
            }
            return;
        };
        let stderr = self.stderr.take();
        let temp_path = self.temp_path.clone();
        let path = self.path.clone();
        let audio_child = self.audio_child.take();
        let audio_path = self.audio_path.take();
        std::thread::spawn(move || {
            // The writer owns ffmpeg's stdin; wait for it to drop it (EOF) so
            // the encoder can finish the container cleanly.
            //
            // Wątek piszący trzyma stdin ffmpeg; czekamy, aż je zwolni (EOF),
            // żeby enkoder domknął kontener.
            if let Some(writer) = writer {
                let _ = writer.join();
            }
            let frames = clock.frames.load(Ordering::Relaxed);
            finalize(
                child,
                stderr,
                temp_path,
                path,
                audio_child,
                audio_path,
                frames,
            );
        });
    }

    fn remove_state(&self) -> std::io::Result<()> {
        match state_path() {
            Some(path) => match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            },
            None => Ok(()),
        }
    }

    fn write_state(&self) {
        let Some(path) = state_path() else {
            return;
        };
        let text = format!(
            "state=recording\nsince={}\npath={}\noutput={}\naudio={}\n",
            self.started_ms,
            self.path.display(),
            self.output,
            u8::from(self.audio)
        );
        let temp = path.with_extension(format!("tmp.{}", std::process::id()));
        if fs::write(&temp, text).is_ok() {
            let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&temp, &path);
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // A recorder dropped without `stop` (session shutdown, error path) must
        // not leave `pw-record` running forever.
        //
        // Rekorder porzucony bez `stop` (koniec sesji, błąd) nie może zostawić
        // działającego `pw-record`.
        if let Some(mut audio) = self.audio_child.take() {
            let _ = audio.kill();
            let _ = audio.wait();
        }
        // Closing the pipe ends ffmpeg; do not wait here so shutdown stays fast.
        //
        // Zamknięcie rury kończy ffmpeg; nie czekamy, żeby zamknięcie było szybkie.
        self.clock.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.remove_state();
    }
}

/// True when the local `ffmpeg` advertises the H.264 encoder.
///
/// Prawda, gdy lokalny `ffmpeg` ma enkoder H.264.
fn ffmpeg_has_libx264() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).contains("libx264"))
        .unwrap_or(false)
}

/// Starts raw PCM capture (`pw-record -a`) into a temporary file.
///
/// Uruchamia przechwytywanie surowego PCM (`pw-record -a`) do pliku tymczasowego.
fn start_audio(path: &Path) -> Result<(Child, PathBuf), String> {
    let audio_path = path.with_extension("audio.pcm");
    let file = fs::File::create(&audio_path)
        .map_err(|err| format!("nie można utworzyć pliku audio: {err}"))?;
    let child = Command::new("pw-record")
        .args([
            "-a",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--format",
            "s16",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("nie można uruchomić pw-record: {err}"))?;
    Ok((child, audio_path))
}

/// Reaps the encoder and muxes the audio track (or renames the video).
///
/// Finalizuje enkoder i dokleja ścieżkę audio (albo zmienia nazwę wideo).
fn finalize(
    mut child: Child,
    stderr: Option<JoinHandle<String>>,
    temp_path: PathBuf,
    path: PathBuf,
    audio_child: Option<Child>,
    audio_path: Option<PathBuf>,
    frames: u64,
) {
    let status = child.wait();
    let error_text = stderr
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    if let Some(mut audio) = audio_child {
        // RAW PCM has no header to finalize, so a hard kill is safe.
        //
        // Surowy PCM nie ma nagłówka do domknięcia, więc twarde ubicie jest bezpieczne.
        let _ = audio.kill();
        let _ = audio.wait();
    }

    if frames == 0 {
        let _ = fs::remove_file(&temp_path);
        if let Some(path) = &audio_path {
            let _ = fs::remove_file(path);
        }
        let message = "nagranie nie zawiera żadnej klatki";
        let _ = notify_shell(&format!("record\terror\t{message}"));
        return;
    }

    if !matches!(status, Ok(status) if status.success()) || !temp_path.is_file() {
        let _ = fs::remove_file(&temp_path);
        if let Some(path) = &audio_path {
            let _ = fs::remove_file(path);
        }
        let message =
            last_line(&error_text).unwrap_or_else(|| "ffmpeg zakończył się błędem".into());
        let _ = notify_shell(&format!("record\terror\t{message}"));
        return;
    }

    let audio_ok = audio_path
        .as_ref()
        .map(|p| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
        .unwrap_or(false);

    if audio_ok {
        let audio = audio_path.as_ref().unwrap();
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&temp_path)
            .args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(audio)
            .args(["-c:v", "copy", "-c:a", "aac", "-b:a", "160k", "-shortest"])
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(status, Ok(status) if status.success()) {
            let _ = fs::remove_file(&temp_path);
            let _ = fs::remove_file(audio);
        } else {
            tracing::warn!("doklejenie audio nie powiodło się; zapisuję samo wideo");
            let _ = fs::remove_file(audio);
            if fs::rename(&temp_path, &path).is_err() && temp_path.is_file() {
                let _ = notify_shell(&format!(
                    "record\terror\tnie można zapisać {}",
                    path.display()
                ));
                return;
            }
        }
    } else {
        if let Some(audio) = &audio_path {
            let _ = fs::remove_file(audio);
        }
        if fs::rename(&temp_path, &path).is_err() {
            let _ = notify_shell(&format!(
                "record\terror\tnie można zapisać {}",
                path.display()
            ));
            return;
        }
    }

    let _ = notify_shell(&format!("record\tstopped\t{}", path.display()));
}

fn last_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()
        .map(str::to_owned)
}

/// Sends one line to `luna-shell` so it can show a toast.
///
/// Wysyła jedną linię do `luna-shell`, żeby pokazał powiadomienie.
pub fn notify_shell(line: &str) -> std::io::Result<()> {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Ok(());
    };
    let socket = Path::new(&runtime).join("luna-shell.sock");
    let mut stream = std::os::unix::net::UnixStream::connect(&socket)?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")
}

/// Sends the "recording started" line to the shell.
///
/// Wysyła do powłoki linię „nagrywanie rozpoczęte”.
pub fn notify_started(path: &Path) {
    let _ = notify_shell(&format!("record\tstarted\t{}", path.display()));
}

/// Sends an error line to the shell.
///
/// Wysyła do powłoki linię błędu.
pub fn notify_error(message: &str) {
    let _ = notify_shell(&format!("record\terror\t{}", message));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_is_clipped_to_the_output() {
        let size = (100, 50);
        let crop =
            |x, y, w, h| region_size(size, Some(Rectangle::new((x, y).into(), (w, h).into())));
        assert_eq!(crop(0, 0, 100, 50), Some((100, 50)));
        assert_eq!(crop(-10, -10, 20, 20), Some((10, 10)));
        assert_eq!(crop(90, 40, 100, 100), Some((10, 10)));
        assert_eq!(crop(200, 200, 10, 10), None);
        assert_eq!(region_size(size, None), Some((100, 50)));
    }

    #[test]
    fn frames_are_cropped_to_a_smaller_size() {
        // 3×3 RGBA, keep the first 2×2.
        let mut data = Vec::new();
        for y in 0..3u8 {
            for x in 0..3u8 {
                data.extend_from_slice(&[x, y, 0, 255]);
            }
        }
        let out = fit_frame(&data, 3, 3, 2, 2);
        assert_eq!(out.len(), 2 * 2 * 4);
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[1, 0, 0, 255]);
        assert_eq!(&out[8..12], &[0, 1, 0, 255]);
    }

    #[test]
    fn frames_are_padded_to_a_larger_size() {
        // A 2×2 frame grows to 3×3: the new row/column stay opaque black.
        let data = vec![255u8; 2 * 2 * 4];
        let out = fit_frame(&data, 2, 2, 3, 3);
        assert_eq!(out.len(), 3 * 3 * 4);
        // Row 0, column 2 is padding.
        assert_eq!(&out[8..12], &[0, 0, 0, 255]);
        // Row 2 is padding.
        assert_eq!(&out[24..28], &[0, 0, 0, 255]);
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn last_line_skips_blank_lines() {
        assert_eq!(last_line("a\n\n b \n"), Some("b".to_owned()));
        assert_eq!(last_line("   "), None);
    }

    #[test]
    fn capture_rate_divides_the_refresh() {
        // Frames must land on retrace boundaries; otherwise they alternate
        // 2/3 vblanks apart and the video visibly judders.
        assert_eq!(fps_divisor(60), Some(30));
        assert_eq!(fps_divisor(75), Some(25));
        assert_eq!(fps_divisor(50), Some(25));
        assert_eq!(fps_divisor(144), Some(24));
        assert_eq!(fps_divisor(90), Some(30));
        assert_eq!(fps_divisor(165), None);
        assert_eq!(fps_divisor(0), None);
    }

    #[test]
    fn newest_pending_frame_wins() {
        // The writer always encodes the latest frame; stale ones are dropped
        // instead of queueing up and stalling the compositor.
        let clock = FrameClock::new();
        clock.publish(vec![1]);
        clock.publish(vec![2]);
        assert_eq!(clock.take(), Some(vec![2]));
        assert_eq!(clock.take(), None);
        assert!(!clock.stopping());
        clock.stop.store(true, Ordering::Relaxed);
        assert!(clock.stopping());
    }
}
