//! Nested winit backend, handy for development on an existing Wayland/X11 session.
//!
//! Backend okienkowy do testów i pracy zagnieżdżonej.

use std::{
    sync::{atomic::Ordering, Mutex},
    time::{Duration, Instant},
};

#[cfg(feature = "egl")]
use smithay::backend::renderer::ImportEgl;
#[cfg(feature = "debug")]
use smithay::{
    backend::{allocator::Fourcc, renderer::ImportMem},
    reexports::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
};

use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        egl::EGLDevice,
        renderer::{
            damage::{Error as OutputDamageTrackerError, OutputDamageTracker},
            element::AsRenderElements,
            gles::GlesRenderer,
            ImportDma, ImportMemWl,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
        SwapBuffersError,
    },
    delegate_dmabuf,
    input::{
        keyboard::LedState,
        pointer::{CursorImageAttributes, CursorImageStatus},
    },
    output::{Mode, Output, PhysicalProperties, Scale as OutputScale, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{protocol::wl_surface, Display},
        winit::platform::pump_events::PumpStatus,
    },
    utils::{IsAlive, Scale, Transform},
    wayland::{
        compositor,
        dmabuf::{
            DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState,
            ImportNotifier,
        },
        presentation::Refresh,
    },
};
use tracing::{error, info, warn};

use crate::{
    drawing::*,
    render::*,
    state::{take_presentation_feedback, Backend, SeleneConfig, SeleneState},
    ui,
};

pub const OUTPUT_NAME: &str = "winit";

pub struct WinitData {
    backend: WinitGraphicsBackend<GlesRenderer>,
    damage_tracker: OutputDamageTracker,
    dmabuf_state: (DmabufState, DmabufGlobal, Option<DmabufFeedback>),
    full_redraw: u8,
    #[cfg(feature = "debug")]
    pub fps: fps_ticker::Fps,
}

impl DmabufHandler for SeleneState<WinitData> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend_data.dmabuf_state.0
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self
            .backend_data
            .backend
            .renderer()
            .import_dmabuf(&dmabuf, None)
            .is_ok()
        {
            let _ = notifier.successful::<SeleneState<WinitData>>();
        } else {
            notifier.failed();
        }
    }
}
delegate_dmabuf!(SeleneState<WinitData>);

impl Backend for WinitData {
    fn seat_name(&self) -> String {
        String::from("winit")
    }
    fn reset_buffers(&mut self, _output: &Output) {
        self.full_redraw = 4;
        // The winit loop blocks in `dispatch_new_events` until the host window
        // produces an event. A compositor-side state change (overview, screenshot,
        // fullscreen) has to wake it explicitly, otherwise the new frame waits for
        // an unrelated mouse/key event.
        //
        // Pętla winit czeka w `dispatch_new_events` na zdarzenie okna. Zmiana stanu
        // po stronie kompozytora (podgląd, zrzut, pełny ekran) musi ją obudzić,
        // inaczej nowa klatka czeka na przypadkowy ruch myszy lub klawisz.
        self.backend.window().request_redraw();
    }
    fn early_import(&mut self, _surface: &wl_surface::WlSurface) {}
    fn update_led_state(&mut self, _led_state: LedState) {}
}

pub fn run_winit(config: SeleneConfig) -> Result<(), Box<dyn std::error::Error>> {
    let mut event_loop = EventLoop::try_new().unwrap();
    let display = Display::new().unwrap();
    let mut display_handle = display.handle();

    #[cfg_attr(not(feature = "egl"), allow(unused_mut))]
    let (mut backend, mut winit) = match winit::init::<GlesRenderer>() {
        Ok(ret) => ret,
        Err(err) => {
            error!("Failed to initialize Winit backend: {}", err);
            return Err(Box::new(err));
        }
    };
    let size = backend.window_size();
    // Follow the host scale factor, so the nested window is not upscaled and blurred.
    //
    // Bierzemy skalę hosta, żeby zagnieżdżone okno nie było rozciągane i rozmywane.
    let scale_factor = backend.scale_factor();

    let mode = Mode {
        size,
        refresh: 60_000,
    };
    let output = Output::new(
        OUTPUT_NAME.to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Smithay".into(),
            model: "Winit".into(),
        },
    );
    let _global = output.create_global::<SeleneState<WinitData>>(&display.handle());
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        Some(OutputScale::Fractional(scale_factor)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);

    #[cfg(feature = "debug")]
    #[allow(deprecated)]
    let fps_image = image::io::Reader::with_format(
        std::io::Cursor::new(FPS_NUMBERS_PNG),
        image::ImageFormat::Png,
    )
    .decode()
    .unwrap();
    #[cfg(feature = "debug")]
    let fps_texture = backend
        .renderer()
        .import_memory(
            &fps_image.to_rgba8(),
            Fourcc::Abgr8888,
            (fps_image.width() as i32, fps_image.height() as i32).into(),
            false,
        )
        .expect("Unable to upload FPS texture");
    #[cfg(feature = "debug")]
    let mut fps_element = FpsElement::new(fps_texture);

    let render_node = EGLDevice::device_for_display(backend.renderer().egl_context().display())
        .and_then(|device| device.try_get_render_node());

    let dmabuf_default_feedback = match render_node {
        Ok(Some(node)) => {
            let dmabuf_formats = backend.renderer().dmabuf_formats();
            let dmabuf_default_feedback = DmabufFeedbackBuilder::new(node.dev_id(), dmabuf_formats)
                .build()
                .unwrap();
            Some(dmabuf_default_feedback)
        }
        Ok(None) => {
            warn!("failed to query render node, dmabuf will use v3");
            None
        }
        Err(err) => {
            warn!(?err, "failed to egl device for display, dmabuf will use v3");
            None
        }
    };

    // if we failed to build dmabuf feedback we fall back to dmabuf v3
    // Note: egl on Mesa requires either v4 or wl_drm (initialized with bind_wl_display)
    let dmabuf_state = if let Some(default_feedback) = dmabuf_default_feedback {
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = dmabuf_state
            .create_global_with_default_feedback::<SeleneState<WinitData>>(
                &display.handle(),
                &default_feedback,
            );
        (dmabuf_state, dmabuf_global, Some(default_feedback))
    } else {
        let dmabuf_formats = backend.renderer().dmabuf_formats();
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global =
            dmabuf_state.create_global::<SeleneState<WinitData>>(&display.handle(), dmabuf_formats);
        (dmabuf_state, dmabuf_global, None)
    };

    #[cfg(feature = "egl")]
    if backend
        .renderer()
        .bind_wl_display(&display.handle())
        .is_ok()
    {
        info!("EGL hardware-acceleration enabled");
    };

    let data = {
        let damage_tracker = OutputDamageTracker::from_output(&output);

        WinitData {
            backend,
            damage_tracker,
            dmabuf_state,
            full_redraw: 0,
            #[cfg(feature = "debug")]
            fps: fps_ticker::Fps::default(),
        }
    };
    let mut state = SeleneState::init(display, event_loop.handle(), data, config, true);
    state
        .shm_state
        .update_formats(state.backend_data.backend.renderer().shm_formats());
    state.space.map_output(&output, (0, 0));
    state.write_session_markers();

    #[cfg(feature = "xwayland")]
    state.start_xwayland();

    info!("Initialization completed, starting the main loop.");

    let mut pointer_element = PointerElement::default();

    while state.running.load(Ordering::SeqCst) {
        // Service compositor-side sources (control socket, IPC, timers) before
        // blocking on the host window. Without this, a `luna-control` command
        // arriving while the nested window is idle would wait for an unrelated
        // mouse or key event. State changes call `reset_buffers`, which requests
        // a redraw and unblocks `dispatch_new_events` below.
        //
        // Obsługujemy źródła kompozytora (gniazdo sterowania, IPC, timery) przed
        // blokowaniem na oknie gospodarza. Bez tego polecenie `luna-control`
        // wysłane przy bezczynnym oknie czekałoby na przypadkowy ruch myszy lub
        // klawisz. Zmiany stanu wołają `reset_buffers`, które prosi o redraw
        // i odblokowuje `dispatch_new_events`.
        if event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .is_err()
        {
            state.running.store(false, Ordering::SeqCst);
            break;
        }

        let status = winit.dispatch_new_events(|event| match event {
            WinitEvent::Resized { size, scale_factor } => {
                // We only have one output
                // Mamy tylko jedno wyjście.
                let output = state.space.outputs().next().unwrap().clone();
                let mode = Mode {
                    size,
                    refresh: 60_000,
                };
                let scale = (scale_factor > 0.0).then_some(OutputScale::Fractional(scale_factor));
                output.change_current_state(Some(mode), None, scale, None);
                output.set_preferred(mode);
                state.space.map_output(&output, (0, 0));
                crate::wm::fixup_positions(&mut state);
                // The winit mode changed; refresh the Settings snapshot.
                //
                // Tryb winit się zmienił; odświeżamy migawkę Ustawień.
                state.write_monitors_snapshot();
            }
            WinitEvent::Input(event) => state.process_input_event_windowed(event, OUTPUT_NAME),
            _ => (),
        });

        if let PumpStatus::Exit(_) = status {
            state.running.store(false, Ordering::SeqCst);
            break;
        }

        // drawing logic
        let mut rendered_frame = false;
        {
            let now = state.clock.now();
            let frame_target = now
                + output
                    .current_mode()
                    .map(|mode| Duration::from_secs_f64(1_000f64 / mode.refresh as f64))
                    .unwrap_or_default();
            state.pre_repaint(&output, frame_target);

            // Resolve the hover preview before the backend borrow below: the
            // title lookup needs `&state`, which would conflict with `backend`.
            //
            // Rozwiązujemy podgląd przed pożyczeniem backendu: szukanie po
            // tytule potrzebuje `&state`, co kłóciłoby się z `backend`.
            let preview_job = state
                .preview_jobs
                .iter()
                .position(|job| job.output == output.name())
                .map(|index| state.preview_jobs.remove(index));
            let preview_window = preview_job
                .as_ref()
                .and_then(|job| state.window_by_preview(&job.app_id, &job.title));

            let backend = &mut state.backend_data.backend;

            // draw the cursor as relevant
            // reset the cursor if the surface is no longer alive
            let mut reset = false;
            if let CursorImageStatus::Surface(ref surface) = state.cursor_status {
                reset = !surface.alive();
            }
            if reset {
                state.cursor_status = CursorImageStatus::default_named();
            }
            let cursor_visible = !matches!(
                state.cursor_status,
                CursorImageStatus::Surface(_) | CursorImageStatus::Hidden
            );

            pointer_element.set_status(state.cursor_status.clone());

            #[cfg(feature = "debug")]
            let fps = state.backend_data.fps.avg().round() as u32;
            #[cfg(feature = "debug")]
            fps_element.update_fps(fps);

            let full_redraw = &mut state.backend_data.full_redraw;
            *full_redraw = full_redraw.saturating_sub(1);

            // Clone what the frame needs before `space` takes a mutable borrow of
            // the state; both are small and this keeps the borrow checker happy.
            //
            // Klonujemy to, czego potrzebuje klatka, zanim `space` pożyczy stan
            // mutowalnie; oba obiekty są małe, a dzięki temu pożyczenia się nie gryzą.
            let overview_state = state.overview.clone();
            let overview_view = overview_state.as_ref().filter(|view| view.output == output);
            let unresponsive_dialog = state.unresponsive.dialog.clone();
            let screenshot_job = state
                .screenshot_jobs
                .iter()
                .position(|job| job.output == output.name())
                .map(|index| state.screenshot_jobs.remove(index));
            let region = state.region_select.clone();
            // Native recording of this output, if one is running.
            //
            // Natywne nagrywanie tego wyjścia, jeśli trwa.
            let record = state
                .recording
                .as_mut()
                .filter(|recorder| recorder.output == output.name());
            // A pending wlr-screencopy request for this output, if any.
            //
            // Oczekujące żądanie wlr-screencopy dla tego wyjścia, jeśli jest.
            let screencopy_job = state
                .screencopy
                .jobs
                .iter()
                .position(|job| job.output == output.name())
                .map(|index| state.screencopy.jobs.remove(index));

            let space = &mut state.space;
            let damage_tracker = &mut state.backend_data.damage_tracker;

            let dnd_icon = state.dnd_icon.as_ref();

            let scale = Scale::from(output.current_scale().fractional_scale());
            let cursor_hotspot =
                if let CursorImageStatus::Surface(ref surface) = state.cursor_status {
                    compositor::with_states(surface, |states| {
                        states
                            .data_map
                            .get::<Mutex<CursorImageAttributes>>()
                            .unwrap()
                            .lock()
                            .unwrap()
                            .hotspot
                    })
                } else {
                    (0, 0).into()
                };
            let cursor_pos = state.pointer.current_location();

            #[cfg(feature = "debug")]
            let mut renderdoc = state.renderdoc.as_mut();

            let age = if *full_redraw > 0 {
                0
            } else {
                backend.buffer_age().unwrap_or(0)
            };
            #[cfg(feature = "debug")]
            let window_handle = backend
                .window()
                .window_handle()
                .map(|handle| {
                    if let RawWindowHandle::Wayland(handle) = handle.as_raw() {
                        handle.surface.as_ptr()
                    } else {
                        std::ptr::null_mut()
                    }
                })
                .unwrap_or_else(|_| std::ptr::null_mut());
            let render_res = backend.bind().and_then(|(renderer, mut fb)| {
                #[cfg(feature = "debug")]
                if let Some(renderdoc) = renderdoc.as_mut() {
                    renderdoc.start_frame_capture(
                        renderer.egl_context().get_context_handle(),
                        window_handle,
                    );
                }

                let mut elements = Vec::<CustomRenderElements<GlesRenderer>>::new();

                elements.extend(
                    pointer_element.render_elements(
                        renderer,
                        (cursor_pos - cursor_hotspot.to_f64())
                            .to_physical(scale)
                            .to_i32_round(),
                        scale,
                        1.0,
                    ),
                );

                // draw the dnd icon if any
                if let Some(icon) = dnd_icon {
                    let dnd_icon_pos = (cursor_pos + icon.offset.to_f64())
                        .to_physical(scale)
                        .to_i32_round();
                    if icon.surface.alive() {
                        elements.extend(AsRenderElements::<GlesRenderer>::render_elements(
                            &smithay::desktop::space::SurfaceTree::from_surface(&icon.surface),
                            renderer,
                            dnd_icon_pos,
                            scale,
                            1.0,
                        ));
                    }
                }

                #[cfg(feature = "debug")]
                elements.push(CustomRenderElements::Fps(fps_element.clone()));

                let now_instant = Instant::now();
                crate::wm::workspace::prune_closing_windows(&mut state.closing_windows, now_instant);
                let output_width_px = output.current_mode().map(|m| m.size.w).unwrap_or(1920);
                let workspace_slide_px = if let Some(tr) = state.workspace_transition {
                    let offset = tr.offset_px(now_instant, output_width_px);
                    if tr.is_finished(now_instant) {
                        state.workspace_transition = None;
                    }
                    offset
                } else {
                    0
                };

                let res = render_output(
                    &output,
                    space,
                    elements,
                    ui::ui_elements(
                        space,
                        state.focused_window,
                        &output,
                        state.snap_preview,
                        unresponsive_dialog.as_ref(),
                        renderer,
                    ),
                    overview_view,
                    screenshot_job
                        .as_ref()
                        .map(|job| (job.path.as_path(), job.crop)),
                    region.as_ref(),
                    preview_job
                        .as_ref()
                        .zip(preview_window.as_ref())
                        .map(|(job, window)| (job.nonce, job.path.as_path(), window)),
                    record,
                    screencopy_job,
                    workspace_slide_px,
                    &state.closing_windows,
                    renderer,
                    &mut fb,
                    damage_tracker,
                    age,
                )
                .map_err(|err| match err {
                    OutputDamageTrackerError::Rendering(err) => err.into(),
                    _ => unreachable!(),
                });

                res
            });

            // The capture happens inside the render pass; the job was already
            // removed before rendering, so a failure does not retry every frame.
            //
            // Przechwycenie odbywa się w trakcie renderowania; zadanie zostało już
            // zdjęte przed rysowaniem, więc błąd nie powtarza się co klatkę.

            match render_res {
                Ok(render_output_result) => {
                    let has_rendered = render_output_result.damage.is_some();
                    rendered_frame = has_rendered;
                    if let Some(damage) = render_output_result.damage {
                        if let Err(err) = backend.submit(Some(damage)) {
                            warn!("Failed to submit buffer: {}", err);
                        }
                    }

                    #[cfg(feature = "debug")]
                    if let Some(renderdoc) = renderdoc.as_mut() {
                        renderdoc.end_frame_capture(
                            backend.renderer().egl_context().get_context_handle(),
                            backend
                                .window()
                                .window_handle()
                                .map(|handle| {
                                    if let RawWindowHandle::Wayland(handle) = handle.as_raw() {
                                        handle.surface.as_ptr()
                                    } else {
                                        std::ptr::null_mut()
                                    }
                                })
                                .unwrap_or_else(|_| std::ptr::null_mut()),
                        );
                    }

                    backend.window().set_cursor_visible(cursor_visible);

                    let states = render_output_result.states;
                    if has_rendered {
                        let mut output_presentation_feedback =
                            take_presentation_feedback(&output, &state.space, &states);
                        output_presentation_feedback.presented(
                            frame_target,
                            output
                                .current_mode()
                                .map(|mode| {
                                    Refresh::fixed(Duration::from_secs_f64(
                                        1_000f64 / mode.refresh as f64,
                                    ))
                                })
                                .unwrap_or(Refresh::Unknown),
                            0,
                            wp_presentation_feedback::Kind::Vsync,
                        )
                    }

                    // Send frame events so that client start drawing their next frame
                    state.post_repaint(&output, frame_target, None, &states);
                }
                Err(SwapBuffersError::ContextLost(err)) => {
                    #[cfg(feature = "debug")]
                    if let Some(renderdoc) = renderdoc.as_mut() {
                        renderdoc.discard_frame_capture(
                            backend.renderer().egl_context().get_context_handle(),
                            backend
                                .window()
                                .window_handle()
                                .map(|handle| {
                                    if let RawWindowHandle::Wayland(handle) = handle.as_raw() {
                                        handle.surface.as_ptr()
                                    } else {
                                        std::ptr::null_mut()
                                    }
                                })
                                .unwrap_or_else(|_| std::ptr::null_mut()),
                        );
                    }

                    error!("Critical Rendering Error: {}", err);
                    state.running.store(false, Ordering::SeqCst);
                }
                Err(err) => warn!("Rendering error: {}", err),
            }
        }

        // Recording needs a steady stream of frames even when nothing on screen
        // changes; nudging the host window keeps `dispatch_new_events` awake.
        //
        // Nagrywanie potrzebuje stałego strumienia klatek, nawet gdy nic się nie
        // zmienia; prośba o redraw nie pozwala pętli zasnąć.
        let recording = state
            .recording
            .as_ref()
            .is_some_and(|recorder| recorder.output == output.name());
        let animations_active = state.has_active_animations(Instant::now());
        if recording || animations_active {
            state.backend_data.backend.window().request_redraw();
        }

        // Adaptacyjny timeout: 4 ms w trakcie aktywnego rysowania/nagrywania/animacji,
        // 16 ms w spoczynku (zdarzenia klientów Wayland i IPC i tak budzą
        // `epoll_wait` natychmiast, bez kręcenia pętli z częstotliwością 1000 Hz).
        let dispatch_timeout = if rendered_frame || recording || animations_active {
            Duration::from_millis(4)
        } else {
            Duration::from_millis(16)
        };
        let result = event_loop.dispatch(Some(dispatch_timeout), &mut state);
        if result.is_err() {
            state.running.store(false, Ordering::SeqCst);
        } else {
            state.space.refresh();
            state.foreign_toplevel.cleanup(&state.space);
            state.sync_global_menu();
            state.popups.cleanup();
            if let Err(err) = display_handle.flush_clients() {
                tracing::warn!(?err, "nie można opróżnić buforów klientów");
            }
        }

        #[cfg(feature = "debug")]
        state.backend_data.fps.tick();
    }

    Ok(())
}
