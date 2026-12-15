//! Recording commands shared by the control socket, the REC tile and shortcuts.
//!
//! Polecenia nagrywania wspólne dla gniazda sterowania, kafelka REC i skrótów.

use smithay::{
    output::Output,
    utils::{Physical, Rectangle},
};
use tracing::{info, warn};

use crate::{
    state::{Backend, RegionIntent, RegionSelect, SeleneState},
    wm::window_manager::active_output,
};

impl<BackendData: Backend> SeleneState<BackendData> {
    /// Starts recording `output` into a fresh MKV file.
    ///
    /// Uruchamia nagrywanie `output` do nowego pliku MKV.
    pub fn start_recording(
        &mut self,
        output: Output,
        crop: Option<Rectangle<i32, Physical>>,
        audio: bool,
    ) {
        if self.recording.is_some() {
            crate::record::notify_error("nagrywanie już trwa");
            return;
        }
        match crate::record::Recorder::start(&output, crop, audio) {
            Ok(recorder) => {
                info!(
                    output = %output.name(),
                    path = %recorder.path.display(),
                    audio,
                    crop = ?crop,
                    "nagrywanie ekranu"
                );
                crate::record::notify_started(&recorder.path);
                self.recording = Some(recorder);
                // A recording needs a frame even when the output is idle.
                //
                // Nagranie potrzebuje klatki, nawet gdy wyjście jest bezczynne.
                self.backend_data.reset_buffers(&output);
                self.backend_data.request_repaint(&output);
            }
            Err(err) => {
                warn!(%err, "nie można rozpocząć nagrywania");
                crate::record::notify_error(&err);
            }
        }
    }

    /// Stops the current recording (finalization happens in the background).
    ///
    /// Zatrzymuje bieżące nagranie (finalizacja dzieje się w tle).
    pub fn stop_recording(&mut self) {
        let Some(recorder) = self.recording.take() else {
            return;
        };
        info!(path = %recorder.path.display(), "koniec nagrywania");
        let name = recorder.output.clone();
        recorder.stop();
        if let Some(output) = self
            .space
            .outputs()
            .find(|output| output.name() == name)
            .cloned()
        {
            self.backend_data.reset_buffers(&output);
            self.backend_data.request_repaint(&output);
        }
    }

    /// Starts or stops recording of the active screen.
    ///
    /// Włącza albo wyłącza nagrywanie aktywnego ekranu.
    pub fn toggle_recording(&mut self, audio: bool) {
        if self.recording.is_some() {
            self.stop_recording();
            return;
        }
        self.start_recording_active(audio);
    }

    /// Starts recording the active screen without toggling.
    ///
    /// Rozpoczyna nagrywanie aktywnego ekranu (bez przełączania).
    pub fn start_recording_active(&mut self, audio: bool) {
        match active_output(self) {
            Some(output) => self.start_recording(output, None, audio),
            None => crate::record::notify_error("brak aktywnego wyjścia"),
        }
    }

    /// Starts recording a named output.
    ///
    /// Rozpoczyna nagrywanie wskazanego wyjścia po nazwie.
    pub fn start_recording_output(&mut self, name: &str, audio: bool) {
        let output = self
            .space
            .outputs()
            .find(|output| output.name() == name)
            .cloned();
        match output {
            Some(output) => self.start_recording(output, None, audio),
            None => crate::record::notify_error("nie ma takiego wyjścia"),
        }
    }

    /// Starts interactive region selection that begins a recording.
    ///
    /// Rozpoczyna interaktywne zaznaczanie obszaru, po którym rusza nagrywanie.
    pub fn request_record_region(&mut self, audio: bool) {
        let Some(output) = active_output(self) else {
            crate::record::notify_error("brak aktywnego wyjścia");
            return;
        };
        self.region_select = Some(RegionSelect {
            output: output.clone(),
            start: None,
            current: None,
            intent: RegionIntent::Record { audio },
        });
        self.backend_data.reset_buffers(&output);
        self.backend_data.request_repaint(&output);
    }
}
