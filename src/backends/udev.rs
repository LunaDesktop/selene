//! Direct DRM/KMS backend: GBM buffers, EGL/GLES rendering, libinput and libseat.
//!
//! Most of this is Anvil's udev backend. We dropped the `display-info`
//! dependency, plugged in Selene's window policy, and kept explicit sync where
//! the driver supports it.
//!
//! Bezpośredni backend DRM/KMS (GBM + EGL + libinput + libseat).
//! Baza z Anvila, bez `libdisplay-info`; polityka okien jest już Selene.

use std::{
    collections::{hash_map::HashMap, HashSet},
    io,
    ops::Not,
    path::Path,
    sync::{atomic::Ordering, Mutex, Once},
    time::{Duration, Instant},
};

use super::drm_scanner::{DrmScanEvent, DrmScanner};
use crate::state::{DndIcon, SurfaceDmabufFeedback};
use crate::{
    drawing::*,
    render::*,
    state::{
        take_presentation_feedback, update_primary_scanout_output, Backend, SeleneConfig,
        SeleneState,
    },
    ui,
    wm::{FullscreenSurface, WindowElement, WindowId, WindowRenderElement},
};
#[cfg(feature = "egl")]
use smithay::backend::renderer::ImportEgl;
#[cfg(feature = "debug")]
use smithay::backend::renderer::{multigpu::MultiTexture, ImportMem};
use smithay::{
    backend::{
        allocator::{
            dmabuf::Dmabuf,
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc, Modifier,
        },
        drm::{
            compositor::{FrameFlags, PrimaryPlaneElement},
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
            CreateDrmNodeError, DrmAccessError, DrmDevice, DrmDeviceFd, DrmError, DrmEvent,
            DrmEventMetadata, DrmEventTime, DrmNode, DrmSurface, NodeType, VrrSupport,
        },
        egl::{self, context::ContextPriority, EGLDevice, EGLDisplay},
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            damage::Error as OutputDamageTrackerError,
            element::{memory::MemoryRenderBuffer, AsRenderElements, RenderElementStates},
            gles::GlesRenderer,
            multigpu::{gbm::GbmGlesBackend, GpuManager, MultiRenderer},
            DebugFlags, ImportDma, ImportMemWl,
        },
        session::{
            libseat::{self, LibSeatSession},
            Event as SessionEvent, Session,
        },
        udev::{all_gpus, primary_gpu, UdevBackend, UdevEvent},
        SwapBuffersError,
    },
    delegate_dmabuf, delegate_drm_lease,
    desktop::{
        space::{Space, SurfaceTree},
        utils::OutputPresentationFeedback,
    },
    input::{
        keyboard::LedState,
        pointer::{CursorImageAttributes, CursorImageStatus},
    },
    output::{Mode as WlMode, Output, PhysicalProperties, Scale as OutputScale},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            EventLoop, LoopHandle, RegistrationToken,
        },
        drm::{
            control::{connector, crtc, Device, Mode as DrmMode, ModeTypeFlags},
            Device as _,
        },
        input::{DeviceCapability, Libinput},
        rustix::fs::OFlags,
        wayland_protocols::wp::{
            linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1,
            presentation_time::server::wp_presentation_feedback,
        },
        wayland_server::{backend::GlobalId, protocol::wl_surface, Display, DisplayHandle},
    },
    utils::{
        DeviceFd, IsAlive, Logical, Monotonic, Physical, Point, Rectangle, Scale, Time, Transform,
    },
    wayland::{
        compositor,
        dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        drm_lease::{
            DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState,
            LeaseRejected,
        },
        drm_syncobj::{supports_syncobj_eventfd, DrmSyncobjHandler, DrmSyncobjState},
        presentation::Refresh,
    },
};
use tracing::{debug, error, info, trace, warn};

// we cannot simply pick the first supported format of the intersection of *all* formats, because:
// - we do not want something like Abgr4444, which looses color information, if something better is available
// - some formats might perform terribly
// - we might need some work-arounds, if one supports modifiers, but the other does not
//
// So lets just pick `ARGB2101010` (10-bit) or `ARGB8888` (8-bit) for now, they are widely supported.
const SUPPORTED_FORMATS: &[Fourcc] = &[
    Fourcc::Abgr2101010,
    Fourcc::Argb2101010,
    Fourcc::Abgr8888,
    Fourcc::Argb8888,
];
const SUPPORTED_FORMATS_8BIT_ONLY: &[Fourcc] = &[Fourcc::Abgr8888, Fourcc::Argb8888];

type UdevRenderer<'a> = MultiRenderer<
    'a,
    'a,
    GbmGlesBackend<GlesRenderer, DrmDeviceFd>,
    GbmGlesBackend<GlesRenderer, DrmDeviceFd>,
>;

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)]
struct UdevOutputId {
    device_id: DrmNode,
    crtc: crtc::Handle,
}

pub struct UdevData {
    pub session: LibSeatSession,
    dh: DisplayHandle,
    dmabuf_state: Option<(DmabufState, DmabufGlobal)>,
    syncobj_state: Option<DrmSyncobjState>,
    primary_gpu: DrmNode,
    gpus: GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>,
    backends: HashMap<DrmNode, BackendData>,
    /// Cache buforów kursora: `(obraz, skala całkowita, bufor)`.
    ///
    /// Cursor buffer cache: `(image, integer scale, buffer)`. The theme may reuse
    /// one bitmap for several requested sizes, so the scale must be part of the key.
    pointer_images: Vec<(usize, i32, MemoryRenderBuffer)>,
    pointer_element: PointerElement,
    #[cfg(feature = "debug")]
    fps_texture: Option<MultiTexture>,
    pointer_image: crate::cursor::Cursor,
    debug_flags: DebugFlags,
    keyboards: Vec<smithay::reexports::input::Device>,
    /// Loop handle used to schedule immediate repaints of idle outputs.
    ///
    /// Uchwyt pętli do planowania natychmiastowych przerysowań bezczynnych wyjść.
    handle: LoopHandle<'static, SeleneState<UdevData>>,
    /// Outputs waiting for an idle repaint; multiple requests coalesce into one frame.
    ///
    /// Wyjścia czekające na przerysowanie; wiele żądań składa się w jedną klatkę.
    pending_repaints: HashSet<UdevOutputId>,
    repaint_scheduled: bool,
}

impl UdevData {
    pub fn set_debug_flags(&mut self, flags: DebugFlags) {
        if self.debug_flags != flags {
            self.debug_flags = flags;

            for backend in self.backends.values_mut() {
                for surface in backend.surfaces.values_mut() {
                    surface.drm_output.set_debug_flags(flags);
                }
            }
        }
    }

    pub fn debug_flags(&self) -> DebugFlags {
        self.debug_flags
    }
}

impl DmabufHandler for SeleneState<UdevData> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend_data.dmabuf_state.as_mut().unwrap().0
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self
            .backend_data
            .gpus
            .single_renderer(&self.backend_data.primary_gpu)
            .and_then(|mut renderer| renderer.import_dmabuf(&dmabuf, None))
            .is_ok()
        {
            dmabuf.set_node(self.backend_data.primary_gpu);
            let _ = notifier.successful::<SeleneState<UdevData>>();
        } else {
            notifier.failed();
        }
    }
}
delegate_dmabuf!(SeleneState<UdevData>);

impl Backend for UdevData {
    const HAS_RELATIVE_MOTION: bool = true;

    fn seat_name(&self) -> String {
        self.session.seat()
    }

    fn reset_buffers(&mut self, output: &Output) {
        if let Some(id) = output.user_data().get::<UdevOutputId>() {
            if let Some(gpu) = self.backends.get_mut(&id.device_id) {
                if let Some(surface) = gpu.surfaces.get_mut(&id.crtc) {
                    surface.drm_output.reset_buffers();
                    surface.frame_pending = false;
                }
            }
        }
        // A buffer reset means the next frame must be a fresh full draw; idle
        // DRM outputs need an explicit repaint request.
        //
        // Reset buforów wymaga świeżej pełnej klatki — bezczynne wyjście DRM
        // trzeba o to poprosić jawnie.
        self.request_repaint(output);
    }

    fn request_repaint(&mut self, output: &Output) {
        let Some(id) = output.user_data().get::<UdevOutputId>().copied() else {
            return;
        };
        if let Some(surface) = self
            .backends
            .get_mut(&id.device_id)
            .and_then(|gpu| gpu.surfaces.get_mut(&id.crtc))
        {
            // Page-flip jest już w locie: nie uruchamiamy kolejnego `render_frame`
            // na GPU (które i tak zostałoby odrzucone z `AlreadySwapped`).
            // Zapamiętujemy żądanie — po VBlanku `frame_finish` od razu odświeży.
            if surface.frame_pending {
                surface.repaint_requested_while_pending = true;
                return;
            }
            // Przy VRR (Adaptive Sync) klatka gry powinna lecieć na ekran bez
            // czekania na timer z poprzedniego VBlanku.
            if surface.vrr_enabled {
                if let Some(token) = surface.repaint_timer.take() {
                    self.handle.remove(token);
                }
            } else if surface.repaint_timer.is_some() {
                // Stałe odświeżanie: timer z `frame_finish` już czeka tuż przed
                // następnym VBlankiem – pozwól mu zebrać najświeższy bufor klienta.
                return;
            }
        }
        if !self.pending_repaints.insert(id) || self.repaint_scheduled {
            return;
        }
        self.repaint_scheduled = true;
        let handle = self.handle.clone();
        let _ = handle.insert_idle(move |data| {
            data.backend_data.repaint_scheduled = false;
            let pending: Vec<UdevOutputId> = data.backend_data.pending_repaints.drain().collect();
            let now = data.clock.now();
            for id in pending {
                data.render(id.device_id, Some(id.crtc), now);
            }
        });
    }

    fn set_output_mode(&mut self, output: &Output, mode: Option<WlMode>) -> Option<WlMode> {
        let id = output.user_data().get::<UdevOutputId>().copied()?;
        let backend = self.backends.get_mut(&id.device_id)?;
        let target = {
            let modes = &backend.surfaces.get(&id.crtc)?.modes;
            match mode {
                // Dokładny tryb: rozmiar + odświeżanie z tolerancją 1 Hz (EDID
                // liczy odświeżanie z timingów, więc 60 Hz bywa 59.94).
                //
                // Exact mode: size + refresh within 1 Hz (EDID timing drift).
                Some(want) => modes.iter().copied().find(|candidate| {
                    let (w, h) = candidate.size();
                    w as i32 == want.size.w
                        && h as i32 == want.size.h
                        && (want.refresh <= 0
                            || (WlMode::from(*candidate).refresh - want.refresh).abs() <= 1000)
                })?,
                // `auto` = tryb preferred z EDID (albo pierwszy zgłoszony).
                //
                // `auto` = EDID preferred mode (or the first advertised one).
                None => modes
                    .iter()
                    .copied()
                    .find(|candidate| candidate.mode_type().contains(ModeTypeFlags::PREFERRED))
                    .or_else(|| modes.first().copied())?,
            }
        };
        backend.drm_output_manager.with_compositors(|compositors| {
            let compositor = compositors.get(&id.crtc)?;
            let mut compositor = compositor.lock().ok()?;
            compositor.use_mode(target).ok()
        })?;
        Some(WlMode::from(target))
    }

    fn set_night_light(&mut self, percent: u8) -> bool {
        let strength = f64::from(percent.min(100)) / 100.0;
        let mut applied = false;
        for backend in self.backends.values() {
            let device = backend.drm_output_manager.device();
            for &crtc in backend.surfaces.keys() {
                let Ok(info) = device.get_crtc(crtc) else {
                    continue;
                };
                let size = info.gamma_length();
                if size == 0 {
                    continue;
                }
                let (red, green, blue) = gamma_ramp(size, strength);
                if device.set_gamma(crtc, &red, &green, &blue).is_ok() {
                    applied = true;
                } else {
                    warn!(?crtc, "night light: nie udało się ustawić gamma");
                }
            }
        }
        applied
    }

    fn supports_night_light(&self) -> bool {
        self.backends.values().any(|backend| {
            let device = backend.drm_output_manager.device();
            backend.surfaces.keys().any(|&crtc| {
                device
                    .get_crtc(crtc)
                    .map(|info| info.gamma_length() > 0)
                    .unwrap_or(false)
            })
        })
    }

    fn early_import(&mut self, surface: &wl_surface::WlSurface) {
        if let Err(err) = self.gpus.early_import(self.primary_gpu, surface) {
            warn!("Early buffer import failed: {}", err);
        }
    }

    fn update_led_state(&mut self, led_state: LedState) {
        for keyboard in self.keyboards.iter_mut() {
            keyboard.led_update(led_state.into());
        }
    }
}

pub fn run_udev(config: SeleneConfig) -> Result<(), Box<dyn std::error::Error>> {
    let mut event_loop = EventLoop::try_new().unwrap();
    let display = Display::new().unwrap();
    let mut display_handle = display.handle();

    /*
     * Initialize session
     */
    let (session, notifier) = match LibSeatSession::new() {
        Ok(ret) => ret,
        Err(err) => {
            error!("Could not initialize a session: {}", err);
            return Err(Box::new(err));
        }
    };

    /*
     * Initialize the compositor
     */
    let detected_primary = || {
        primary_gpu(session.seat())
            .unwrap()
            .and_then(|x| {
                DrmNode::from_path(x)
                    .ok()?
                    .node_with_type(NodeType::Render)?
                    .ok()
            })
            .unwrap_or_else(|| {
                all_gpus(session.seat())
                    .unwrap()
                    .into_iter()
                    .find_map(|x| DrmNode::from_path(x).ok())
                    .expect("No GPU!")
            })
    };
    let primary_gpu = match std::env::var("SELENE_DRM_DEVICE") {
        Ok(var) => match DrmNode::from_path(var) {
            Ok(node) => node,
            Err(err) => {
                warn!(?err, "niepoprawny SELENE_DRM_DEVICE — używam autodetekcji");
                detected_primary()
            }
        },
        Err(_) => detected_primary(),
    };
    info!("Using {} as primary gpu.", primary_gpu);

    let gpus =
        GpuManager::new(GbmGlesBackend::with_context_priority(ContextPriority::High)).unwrap();

    let data = UdevData {
        dh: display_handle.clone(),
        dmabuf_state: None,
        syncobj_state: None,
        session,
        primary_gpu,
        gpus,
        backends: HashMap::new(),
        pointer_image: crate::cursor::Cursor::load(),
        pointer_images: Vec::new(),
        pointer_element: PointerElement::default(),
        #[cfg(feature = "debug")]
        fps_texture: None,
        debug_flags: DebugFlags::empty(),
        keyboards: Vec::new(),
        handle: event_loop.handle(),
        pending_repaints: HashSet::new(),
        repaint_scheduled: false,
    };
    let mut state = SeleneState::init(display, event_loop.handle(), data, config, true);

    /*
     * Initialize the udev backend
     */
    let udev_backend = match UdevBackend::new(&state.seat_name) {
        Ok(ret) => ret,
        Err(err) => {
            error!(error = ?err, "Failed to initialize udev backend");
            return Err(Box::new(err));
        }
    };

    /*
     * Initialize libinput backend
     */
    let mut libinput_context = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(
        state.backend_data.session.clone().into(),
    );
    libinput_context.udev_assign_seat(&state.seat_name).unwrap();
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());

    /*
     * Bind all our objects that get driven by the event loop
     */
    event_loop
        .handle()
        .insert_source(libinput_backend, move |mut event, _, data| {
            let dh = data.backend_data.dh.clone();
            if let InputEvent::DeviceAdded { device } = &mut event {
                if device.has_capability(DeviceCapability::Keyboard) {
                    if let Some(led_state) = data
                        .seat
                        .get_keyboard()
                        .map(|keyboard| keyboard.led_state())
                    {
                        device.led_update(led_state.into());
                    }
                    data.backend_data.keyboards.push(device.clone());
                }
            } else if let InputEvent::DeviceRemoved { ref device } = event {
                if device.has_capability(DeviceCapability::Keyboard) {
                    data.backend_data.keyboards.retain(|item| item != device);
                }
            }

            data.process_input_event(&dh, event)
        })
        .unwrap();

    event_loop
        .handle()
        .insert_source(notifier, move |event, &mut (), data| match event {
            SessionEvent::PauseSession => {
                libinput_context.suspend();
                info!("pausing session");

                for backend in data.backend_data.backends.values_mut() {
                    backend.drm_output_manager.pause();
                    for surface in backend.surfaces.values_mut() {
                        surface.frame_pending = false;
                        surface.repaint_requested_while_pending = false;
                        if let Some(token) = surface.repaint_timer.take() {
                            data.handle.remove(token);
                        }
                    }
                    backend.active_leases.clear();
                    if let Some(lease_global) = backend.leasing_global.as_mut() {
                        lease_global.suspend();
                    }
                }
            }
            SessionEvent::ActivateSession => {
                info!("resuming session");

                if let Err(err) = libinput_context.resume() {
                    error!("Failed to resume libinput context: {:?}", err);
                }
                for (node, backend) in data
                    .backend_data
                    .backends
                    .iter_mut()
                    .map(|(handle, backend)| (*handle, backend))
                {
                    // if we do not care about flicking (caused by modesetting) we could just
                    // pass true for disable connectors here. this would make sure our drm
                    // device is in a known state (all connectors and planes disabled).
                    // but for demonstration we choose a more optimistic path by leaving the
                    // state as is and assume it will just work. If this assumption fails
                    // we will try to reset the state when trying to queue a frame.
                    backend
                        .drm_output_manager
                        .activate(false)
                        .expect("failed to activate drm backend");
                    for surface in backend.surfaces.values_mut() {
                        surface.frame_pending = false;
                        surface.repaint_requested_while_pending = false;
                        if let Some(token) = surface.repaint_timer.take() {
                            data.handle.remove(token);
                        }
                    }
                    if let Some(lease_global) = backend.leasing_global.as_mut() {
                        lease_global.resume::<SeleneState<UdevData>>();
                    }
                    data.handle
                        .insert_idle(move |data| data.render(node, None, data.clock.now()));
                }
            }
        })
        .unwrap();

    // We try to initialize the primary node before others to make sure
    // any display only node can fall back to the primary node for rendering
    let primary_node = primary_gpu
        .node_with_type(NodeType::Primary)
        .and_then(|node| node.ok());
    let primary_device = udev_backend.device_list().find(|(device_id, _)| {
        primary_node
            .map(|primary_node| *device_id == primary_node.dev_id())
            .unwrap_or(false)
            || *device_id == primary_gpu.dev_id()
    });

    if let Some((device_id, path)) = primary_device {
        let node = DrmNode::from_dev_id(device_id).expect("failed to get primary node");
        state
            .device_added(node, path)
            .expect("failed to initialize primary node");
    }

    let primary_device_id = primary_device.map(|(device_id, _)| device_id);
    for (device_id, path) in udev_backend.device_list() {
        if Some(device_id) == primary_device_id {
            continue;
        }

        if let Err(err) = DrmNode::from_dev_id(device_id)
            .map_err(DeviceAddError::DrmNode)
            .and_then(|node| state.device_added(node, path))
        {
            error!("Skipping device {device_id}: {err}");
        }
    }
    state.shm_state.update_formats(
        state
            .backend_data
            .gpus
            .single_renderer(&primary_gpu)
            .unwrap()
            .shm_formats(),
    );

    #[cfg_attr(not(feature = "egl"), allow(unused_mut))]
    let mut renderer = state
        .backend_data
        .gpus
        .single_renderer(&primary_gpu)
        .unwrap();

    #[cfg(feature = "debug")]
    {
        #[allow(deprecated)]
        let fps_image = image::io::Reader::with_format(
            std::io::Cursor::new(FPS_NUMBERS_PNG),
            image::ImageFormat::Png,
        )
        .decode()
        .unwrap();
        let fps_texture = renderer
            .import_memory(
                &fps_image.to_rgba8(),
                Fourcc::Abgr8888,
                (fps_image.width() as i32, fps_image.height() as i32).into(),
                false,
            )
            .expect("Unable to upload FPS texture");

        for backend in state.backend_data.backends.values_mut() {
            for surface in backend.surfaces.values_mut() {
                surface.fps_element = Some(FpsElement::new(fps_texture.clone()));
            }
        }
        state.backend_data.fps_texture = Some(fps_texture);
    }

    #[cfg(feature = "egl")]
    {
        info!(
            ?primary_gpu,
            "Trying to initialize EGL Hardware Acceleration",
        );
        match renderer.bind_wl_display(&display_handle) {
            Ok(_) => info!("EGL hardware-acceleration enabled"),
            Err(err) => info!(?err, "Failed to initialize EGL hardware-acceleration"),
        }
    }

    // init dmabuf support with format list from our primary gpu
    let dmabuf_formats = renderer.dmabuf_formats();
    let default_feedback = DmabufFeedbackBuilder::new(primary_gpu.dev_id(), dmabuf_formats)
        .build()
        .unwrap();
    let mut dmabuf_state = DmabufState::new();
    let global = dmabuf_state.create_global_with_default_feedback::<SeleneState<UdevData>>(
        &display_handle,
        &default_feedback,
    );
    state.backend_data.dmabuf_state = Some((dmabuf_state, global));

    let gpus = &mut state.backend_data.gpus;
    state
        .backend_data
        .backends
        .iter_mut()
        .for_each(|(node, backend_data)| {
            // Update the per drm surface dmabuf feedback
            backend_data.surfaces.values_mut().for_each(|surface_data| {
                surface_data.dmabuf_feedback = surface_data.dmabuf_feedback.take().or_else(|| {
                    surface_data.drm_output.with_compositor(|compositor| {
                        get_surface_dmabuf_feedback(
                            primary_gpu,
                            surface_data.render_node,
                            *node,
                            gpus,
                            compositor.surface(),
                        )
                    })
                });
            });
        });

    // Expose syncobj protocol if supported by primary GPU
    if let Some(primary_node) = state
        .backend_data
        .primary_gpu
        .node_with_type(NodeType::Primary)
        .and_then(|x| x.ok())
    {
        if let Some(backend) = state.backend_data.backends.get(&primary_node) {
            let import_device = backend.drm_output_manager.device().device_fd().clone();
            if supports_syncobj_eventfd(&import_device) {
                let syncobj_state =
                    DrmSyncobjState::new::<SeleneState<UdevData>>(&display_handle, import_device);
                state.backend_data.syncobj_state = Some(syncobj_state);
            }
        }
    }

    event_loop
        .handle()
        .insert_source(udev_backend, move |event, _, data| match event {
            UdevEvent::Added { device_id, path } => {
                if let Err(err) = DrmNode::from_dev_id(device_id)
                    .map_err(DeviceAddError::DrmNode)
                    .and_then(|node| data.device_added(node, &path))
                {
                    error!("Skipping device {device_id}: {err}");
                }
            }
            UdevEvent::Changed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    data.device_changed(node)
                }
            }
            UdevEvent::Removed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    data.device_removed(node)
                }
            }
        })
        .unwrap();

    /*
     * Start XWayland if supported
     */
    #[cfg(feature = "xwayland")]
    state.start_xwayland();

    /*
     * And run our loop
     */

    while state.running.load(Ordering::SeqCst) {
        // Wszystkie źródła (Wayland, libinput, udev, DRM, timery, IPC, XWayland)
        // są w `calloop`, więc w bezruchu kompozytor śpi bez wybudzeń co 16 ms.
        let result = event_loop.dispatch(None, &mut state);
        if result.is_err() {
            state.running.store(false, Ordering::SeqCst);
        } else {
            state.space.refresh();
            state.foreign_toplevel.cleanup(&state.space);
            state.sync_global_menu();
            state.popups.cleanup();
            if let Err(err) = display_handle.flush_clients() {
                warn!(?err, "nie można opróżnić buforów klientów");
            }
        }
    }

    Ok(())
}

impl DrmLeaseHandler for SeleneState<UdevData> {
    fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        self.backend_data
            .backends
            .get_mut(&node)
            .unwrap()
            .leasing_global
            .as_mut()
            .unwrap()
    }

    fn lease_request(
        &mut self,
        node: DrmNode,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let backend = self
            .backend_data
            .backends
            .get(&node)
            .ok_or(LeaseRejected::default())?;

        let drm_device = backend.drm_output_manager.device();
        let mut builder = DrmLeaseBuilder::new(drm_device);
        for conn in request.connectors {
            if let Some((_, crtc)) = backend
                .non_desktop_connectors
                .iter()
                .find(|(handle, _)| *handle == conn)
            {
                builder.add_connector(conn);
                builder.add_crtc(*crtc);
                let planes = drm_device.planes(crtc).map_err(LeaseRejected::with_cause)?;
                let (primary_plane, primary_plane_claim) = planes
                    .primary
                    .iter()
                    .find_map(|plane| {
                        drm_device
                            .claim_plane(plane.handle, *crtc)
                            .map(|claim| (plane, claim))
                    })
                    .ok_or_else(LeaseRejected::default)?;
                builder.add_plane(primary_plane.handle, primary_plane_claim);
                if let Some((cursor, claim)) = planes.cursor.iter().find_map(|plane| {
                    drm_device
                        .claim_plane(plane.handle, *crtc)
                        .map(|claim| (plane, claim))
                }) {
                    builder.add_plane(cursor.handle, claim);
                }
            } else {
                tracing::warn!(
                    ?conn,
                    "Lease requested for desktop connector, denying request"
                );
                return Err(LeaseRejected::default());
            }
        }

        Ok(builder)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        let backend = self.backend_data.backends.get_mut(&node).unwrap();
        backend.active_leases.push(lease);
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease: u32) {
        let backend = self.backend_data.backends.get_mut(&node).unwrap();
        backend.active_leases.retain(|l| l.id() != lease);
    }
}

delegate_drm_lease!(SeleneState<UdevData>);

impl DrmSyncobjHandler for SeleneState<UdevData> {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.backend_data.syncobj_state.as_mut()
    }
}
smithay::delegate_drm_syncobj!(SeleneState<UdevData>);

struct SurfaceData {
    dh: DisplayHandle,
    device_id: DrmNode,
    render_node: Option<DrmNode>,
    global: Option<GlobalId>,
    drm_output: DrmOutput<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        Option<OutputPresentationFeedback>,
        DrmDeviceFd,
    >,
    disable_direct_scanout: bool,
    disable_hw_cursor: bool,
    vrr_support: VrrSupport,
    vrr_enabled: bool,
    /// Tryby zgłoszone przez złącze (pełne dane DRM do `use_mode`).
    modes: Vec<DrmMode>,
    #[cfg(feature = "debug")]
    fps: fps_ticker::Fps,
    #[cfg(feature = "debug")]
    fps_element: Option<FpsElement<MultiTexture>>,
    dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    last_presentation_time: Option<Time<Monotonic>>,
    vblank_throttle_timer: Option<RegistrationToken>,
    /// Czy page-flip DRM jest aktualnie w toku (czeka na VBlank).
    /// Zapobiega marnowaniu przebiegów GPU kończących się `AlreadySwapped`.
    frame_pending: bool,
    /// Czy klient wysłał nowy commit w trakcie trwającego page-flipu.
    repaint_requested_while_pending: bool,
    /// Aktywny timer kolejnego przerysowania (anulowany natychmiast w VRR).
    repaint_timer: Option<RegistrationToken>,
}

impl Drop for SurfaceData {
    fn drop(&mut self) {
        if let Some(global) = self.global.take() {
            self.dh.remove_global::<SeleneState<UdevData>>(global);
        }
    }
}

struct BackendData {
    surfaces: HashMap<crtc::Handle, SurfaceData>,
    non_desktop_connectors: Vec<(connector::Handle, crtc::Handle)>,
    leasing_global: Option<DrmLeaseState>,
    active_leases: Vec<DrmLease>,
    drm_output_manager: DrmOutputManager<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        Option<OutputPresentationFeedback>,
        DrmDeviceFd,
    >,
    drm_scanner: DrmScanner,
    render_node: Option<DrmNode>,
    registration_token: RegistrationToken,
}

#[derive(Debug, thiserror::Error)]
enum DeviceAddError {
    #[error("Failed to open device using libseat: {0}")]
    DeviceOpen(libseat::Error),
    #[error("Failed to initialize drm device: {0}")]
    DrmDevice(DrmError),
    #[error("Failed to initialize gbm device: {0}")]
    GbmDevice(std::io::Error),
    #[error("Failed to access drm node: {0}")]
    DrmNode(CreateDrmNodeError),
    #[error("Failed to add device to GpuManager: {0}")]
    AddNode(egl::Error),
    #[error("The device has no render node")]
    NoRenderNode,
    #[error("Primary GPU is missing")]
    PrimaryGpuMissing,
}

fn get_surface_dmabuf_feedback(
    primary_gpu: DrmNode,
    render_node: Option<DrmNode>,
    scanout_node: DrmNode,
    gpus: &mut GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>,
    surface: &DrmSurface,
) -> Option<SurfaceDmabufFeedback> {
    let primary_formats = gpus.single_renderer(&primary_gpu).ok()?.dmabuf_formats();
    let render_formats = if let Some(render_node) = render_node {
        gpus.single_renderer(&render_node).ok()?.dmabuf_formats()
    } else {
        FormatSet::default()
    };

    let all_render_formats = primary_formats
        .iter()
        .chain(render_formats.iter())
        .copied()
        .collect::<FormatSet>();

    let planes = surface.planes().clone();

    // We limit the scan-out tranche to formats we can also render from
    // so that there is always a fallback render path available in case
    // the supplied buffer can not be scanned out directly
    let planes_formats = surface
        .plane_info()
        .formats
        .iter()
        .copied()
        .chain(planes.overlay.into_iter().flat_map(|p| p.formats))
        .collect::<FormatSet>()
        .intersection(&all_render_formats)
        .copied()
        .collect::<FormatSet>();

    let builder = DmabufFeedbackBuilder::new(primary_gpu.dev_id(), primary_formats);
    let render_feedback = if let Some(render_node) = render_node {
        builder
            .clone()
            .add_preference_tranche(render_node.dev_id(), None, render_formats.clone())
            .build()
            .unwrap()
    } else {
        builder.clone().build().unwrap()
    };

    let scanout_feedback = builder
        .add_preference_tranche(
            surface.device_fd().dev_id().unwrap(),
            Some(zwp_linux_dmabuf_feedback_v1::TrancheFlags::Scanout),
            planes_formats,
        )
        .add_preference_tranche(scanout_node.dev_id(), None, render_formats)
        .build()
        .unwrap();

    Some(SurfaceDmabufFeedback {
        render_feedback,
        scanout_feedback,
    })
}

impl SeleneState<UdevData> {
    fn device_added(&mut self, node: DrmNode, path: &Path) -> Result<(), DeviceAddError> {
        // Try to open the device
        let fd = self
            .backend_data
            .session
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(DeviceAddError::DeviceOpen)?;

        let fd = DrmDeviceFd::new(DeviceFd::from(fd));

        let (drm, notifier) =
            DrmDevice::new(fd.clone(), true).map_err(DeviceAddError::DrmDevice)?;
        let gbm = GbmDevice::new(fd).map_err(DeviceAddError::GbmDevice)?;

        let registration_token = self
            .handle
            .insert_source(
                notifier,
                move |event, metadata, data: &mut SeleneState<_>| match event {
                    DrmEvent::VBlank(crtc) => {
                        profiling::scope!("vblank", &format!("{crtc:?}"));
                        data.frame_finish(node, crtc, metadata);
                    }
                    DrmEvent::Error(error) => {
                        error!("{:?}", error);
                    }
                },
            )
            .unwrap();

        let mut try_initialize_gpu = || {
            let display = unsafe { EGLDisplay::new(gbm.clone()).map_err(DeviceAddError::AddNode)? };
            let egl_device =
                EGLDevice::device_for_display(&display).map_err(DeviceAddError::AddNode)?;

            // GPU programowy (llvmpipe / EGL_MESA_device_software): VM bez
            // akceleracji 3D (QEMU std/virtio bez virgl, VirtualBox bez 3D)
            // albo karta bez sterownika 3D. Wcześniej taki device był
            // odrzucany (NoRenderNode), Selene panikował i sesja Luna nie
            // wstawała wcale. Dopuszczamy renderowanie na CPU.
            if egl_device.is_software() {
                warn!("EGL device is software (llvmpipe) - renderuje na CPU");
            }

            let render_node = egl_device
                .try_get_render_node()
                .ok()
                .flatten()
                .unwrap_or(node);
            self.backend_data
                .gpus
                .as_mut()
                .add_node(render_node, gbm.clone())
                .map_err(DeviceAddError::AddNode)?;

            std::result::Result::<DrmNode, DeviceAddError>::Ok(render_node)
        };

        let render_node = try_initialize_gpu()
            .inspect_err(|err| {
                warn!(?err, "failed to initialize gpu");
            })
            .ok();

        let allocator = render_node
            .is_some()
            .then(|| {
                GbmAllocator::new(
                    gbm.clone(),
                    GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                )
            })
            .or_else(|| {
                self.backend_data
                    .backends
                    .get(&self.backend_data.primary_gpu)
                    .or_else(|| {
                        self.backend_data.backends.values().find(|backend| {
                            backend.render_node == Some(self.backend_data.primary_gpu)
                        })
                    })
                    .map(|backend| backend.drm_output_manager.allocator().clone())
            })
            .ok_or(DeviceAddError::PrimaryGpuMissing)?;

        let framebuffer_exporter = GbmFramebufferExporter::new(gbm.clone(), render_node);

        let color_formats = if std::env::var("SELENE_DISABLE_10BIT").is_ok() {
            SUPPORTED_FORMATS_8BIT_ONLY
        } else {
            SUPPORTED_FORMATS
        };
        let mut renderer = self
            .backend_data
            .gpus
            .single_renderer(&render_node.unwrap_or(self.backend_data.primary_gpu))
            .unwrap();
        let render_formats = renderer
            .as_mut()
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .filter(|format| render_node.is_some() || format.modifier == Modifier::Linear)
            .copied()
            .collect::<FormatSet>();

        let drm_output_manager = DrmOutputManager::new(
            drm,
            allocator,
            framebuffer_exporter,
            Some(gbm),
            color_formats.iter().copied(),
            render_formats,
        );

        let leasing_global = {
            let dh = self.display_handle.clone();
            DrmLeaseState::new_with_filter::<SeleneState<UdevData>, _>(
                &self.display_handle,
                &node,
                move |client| crate::trust::trusted_client(client, &dh),
            )
            .inspect_err(|err| {
                warn!(?err, "Failed to initialize drm lease global for: {}", node);
            })
            .ok()
        };

        self.backend_data.backends.insert(
            node,
            BackendData {
                registration_token,
                drm_output_manager,
                drm_scanner: DrmScanner::new(),
                non_desktop_connectors: Vec::new(),
                render_node,
                surfaces: HashMap::new(),
                leasing_global,
                active_leases: Vec::new(),
            },
        );

        self.device_changed(node);

        Ok(())
    }

    fn connector_connected(
        &mut self,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        let render_node = device.render_node.unwrap_or(self.backend_data.primary_gpu);
        let mut renderer = self
            .backend_data
            .gpus
            .single_renderer(&render_node)
            .unwrap();

        let output_name = format!(
            "{}-{}",
            connector.interface().as_str(),
            connector.interface_id()
        );
        info!(?crtc, "Trying to setup connector {}", output_name,);

        let drm_device = device.drm_output_manager.device();

        let non_desktop = drm_device
            .get_properties(connector.handle())
            .ok()
            .and_then(|props| {
                let (info, value) = props
                    .into_iter()
                    .filter_map(|(handle, value)| {
                        let info = drm_device.get_property(handle).ok()?;

                        Some((info, value))
                    })
                    .find(|(info, _)| info.name().to_str() == Ok("non-desktop"))?;

                info.value_type().convert_value(value).as_boolean()
            })
            .unwrap_or(false);

        let make = "DRM".to_string();
        let model = output_name.clone();

        if non_desktop {
            info!(
                "Connector {} is non-desktop, setting up for leasing",
                output_name
            );
            device
                .non_desktop_connectors
                .push((connector.handle(), crtc));
            if let Some(lease_state) = device.leasing_global.as_mut() {
                lease_state.add_connector::<SeleneState<UdevData>>(
                    connector.handle(),
                    output_name,
                    format!("{} {}", make, model),
                );
            }
        } else {
            // Default: the EDID preferred mode. A saved mode from Settings wins
            // over it (see below), so a user choice survives logout.
            //
            // Domyślnie tryb preferred z EDID; zapisany tryb z Ustawień ma
            // pierwszeństwo (niżej), więc wybór użytkownika przeżywa wylogowanie.
            let default_mode_id = connector
                .modes()
                .iter()
                .position(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
                .unwrap_or(0);
            let default_mode = connector.modes()[default_mode_id];

            // Tryb zapisany w Ustawieniach ma pierwszeństwo nad EDID preferred —
            // bez tego wybrana rozdzielczość wracała do „preferred” po wylogowaniu.
            //
            // A mode saved in Settings wins over the EDID preferred mode; without
            // this, the chosen resolution reverted after logout.
            let saved = libluna_core::display::DisplaySettings::load().mode_for(&output_name);
            let drm_mode = saved
                .and_then(|wanted| {
                    connector
                        .modes()
                        .iter()
                        .copied()
                        .filter(|mode| {
                            let (w, h) = mode.size();
                            w == wanted.width && h == wanted.height
                        })
                        .max_by_key(|mode| {
                            let refresh = WlMode::from(*mode).refresh;
                            let exact = wanted.refresh == 0
                                || ((refresh as f64 / 1000.0).round() as u16)
                                    .abs_diff(wanted.refresh)
                                    <= 1;
                            (exact, refresh)
                        })
                })
                .unwrap_or(default_mode);
            let wl_mode = WlMode::from(drm_mode);

            let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
            let output = Output::new(
                output_name.clone(),
                PhysicalProperties {
                    size: (phys_w as i32, phys_h as i32).into(),
                    subpixel: connector.subpixel().into(),
                    make,
                    model,
                },
            );
            let global = output.create_global::<SeleneState<UdevData>>(&self.display_handle);

            let x = self.space.outputs().fold(0, |acc, o| {
                acc + self.space.output_geometry(o).unwrap().size.w
            });
            // Prefer a saved physical layout, then the position remembered during
            // a temporary unplug, and only then append the output horizontally.
            // Dzięki temu ponowne podłączenie nie resetuje układu monitorów.
            let saved_position = libluna_core::display::DisplaySettings::load()
                .position_for(&output_name)
                .map(|(x, y)| (x, y).into())
                .or_else(|| self.output_positions.get(&output_name).copied());
            let position = saved_position.unwrap_or_else(|| (x, 0).into());

            // Skala UI: `SELENE_SCALE` (nadpisanie do testów) → `displays.conf`
            // (Ustawienia → Ekran) → 1.0.
            //
            // UI scale: `SELENE_SCALE` (test override) → `displays.conf`
            // (Settings → Screen) → 1.0.
            let output_scale = ui_scale(&output.name());

            output.set_preferred(wl_mode);
            output.change_current_state(Some(wl_mode), None, output_scale, Some(position));
            // Advertise every connector mode so Settings can list real
            // resolutions and the `luna-monitors` snapshot is complete.
            //
            // Ogłaszamy wszystkie tryby złącza, żeby Ustawienia miały prawdziwą
            // listę rozdzielczości, a migawka `luna-monitors` była kompletna.
            for mode in connector.modes() {
                output.add_mode(WlMode::from(*mode));
            }
            self.space.map_output(&output, position);
            self.output_positions
                .insert(output.name().to_owned(), position);

            // Reattach windows that were moved to the surviving output while
            // this connector was absent.
            let output_name = output.name().to_owned();
            let restore: Vec<_> = self
                .disconnected_window_locations
                .iter()
                .filter(|(_, (name, _))| name == &output_name)
                .map(|(id, (_, location))| (*id, *location))
                .collect();
            for (id, location) in restore {
                if let Some(window) = self.windows.get(&id).cloned() {
                    self.space.map_element(window, location, false);
                }
                self.disconnected_window_locations.remove(&id);
            }

            output.user_data().insert_if_missing(|| UdevOutputId {
                crtc,
                device_id: node,
            });

            #[cfg(feature = "debug")]
            let fps_element = self.backend_data.fps_texture.clone().map(FpsElement::new);

            let driver = match drm_device.get_driver() {
                Ok(driver) => driver,
                Err(err) => {
                    warn!("Failed to query drm driver: {}", err);
                    return;
                }
            };

            let mut planes = match drm_device.planes(&crtc) {
                Ok(planes) => planes,
                Err(err) => {
                    warn!("Failed to query crtc planes: {}", err);
                    return;
                }
            };

            // Using an overlay plane on a nvidia card breaks
            if driver
                .name()
                .to_string_lossy()
                .to_lowercase()
                .contains("nvidia")
                || driver
                    .description()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains("nvidia")
            {
                planes.overlay = vec![];
            }

            let drm_output = match device
                .drm_output_manager
                .initialize_output::<_, OutputRenderElements<UdevRenderer<'_>, WindowRenderElement<UdevRenderer<'_>>>>(
                    crtc,
                    drm_mode,
                    &[connector.handle()],
                    &output,
                    Some(planes),
                    &mut renderer,
                    &DrmOutputRenderElements::default(),
                ) {
                Ok(drm_output) => drm_output,
                Err(err) => {
                    warn!("Failed to initialize drm output: {}", err);
                    return;
                }
            };

            let disable_direct_scanout = std::env::var("SELENE_DISABLE_DIRECT_SCANOUT").is_ok();
            let disable_hw_cursor = std::env::var("SELENE_DISABLE_HW_CURSOR")
                .ok()
                .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));

            let (dmabuf_feedback, vrr_support) = drm_output.with_compositor(|compositor| {
                compositor.set_debug_flags(self.backend_data.debug_flags);

                let vrr = compositor
                    .vrr_supported(connector.handle())
                    .unwrap_or(VrrSupport::NotSupported);

                let feedback = get_surface_dmabuf_feedback(
                    self.backend_data.primary_gpu,
                    device.render_node,
                    node,
                    &mut self.backend_data.gpus,
                    compositor.surface(),
                );
                (feedback, vrr)
            });

            if !matches!(vrr_support, VrrSupport::NotSupported) {
                info!(output = %output.name(), ?vrr_support, "VRR (Adaptive Sync) dostępny");
            }

            let surface = SurfaceData {
                dh: self.display_handle.clone(),
                device_id: node,
                render_node: device.render_node,
                global: Some(global),
                drm_output,
                disable_direct_scanout,
                disable_hw_cursor,
                vrr_support,
                vrr_enabled: false,
                modes: connector.modes().to_vec(),
                #[cfg(feature = "debug")]
                fps: fps_ticker::Fps::default(),
                #[cfg(feature = "debug")]
                fps_element,
                dmabuf_feedback,
                last_presentation_time: None,
                vblank_throttle_timer: None,
                frame_pending: false,
                repaint_requested_while_pending: false,
                repaint_timer: None,
            };

            device.surfaces.insert(crtc, surface);

            // kick-off rendering
            self.handle.insert_idle(move |state| {
                state.render_surface(node, crtc, state.clock.now());
            });
        }

        // Nowe wyjście dostaje zapisaną korektę gamma (night light).
        let night = self.night_light;
        self.backend_data.set_night_light(night);

        // The new output is in `Space`; refresh the snapshot read by Settings.
        //
        // Nowe wyjście jest już w `Space`; odświeżamy migawkę dla Ustawień.
        self.write_session_markers();
    }

    /// Przywraca pozycje wszystkich podłączonych wyjść po powrocie monitora.
    ///
    /// `connector_disconnected` woła `compact_outputs`, które przenosi ocalałe
    /// wyjścia do `(0,0)`. Po ponownym podłączeniu monitora trzeba przywrócić
    /// cały zapisany układ (a nie tylko nowe wyjście), żeby ekrany znów były
    /// obok siebie, a nie w tym samym miejscu (kopiowanie).
    ///
    /// Restores every current output's saved position after a monitor returns.
    /// Restoring only the new output left the surviving one at `(0,0)` from
    /// `compact_outputs`, so both outputs overlapped (mirrored) until relogin.
    fn restore_output_layout(&mut self) {
        let outputs: Vec<_> = self.space.outputs().cloned().collect();
        if outputs.is_empty() {
            return;
        }
        let sizes: Vec<(String, (i32, i32))> = outputs
            .iter()
            .map(|output| {
                let size = self
                    .space
                    .output_geometry(output)
                    .map(|geometry| (geometry.size.w, geometry.size.h))
                    .unwrap_or((0, 0));
                (output.name().to_owned(), size)
            })
            .collect();
        let settings = libluna_core::display::DisplaySettings::load();
        let mut saved = HashMap::new();
        for (name, preference) in settings.outputs() {
            if let Some(position) = preference.position {
                saved.insert(name.to_owned(), position);
            }
        }
        let remembered: HashMap<String, (i32, i32)> = self
            .output_positions
            .iter()
            .map(|(name, point)| (name.clone(), (point.x, point.y)))
            .collect();
        let positions = restored_output_positions(&sizes, &saved, &remembered);
        for (output, (x, y)) in outputs.iter().zip(positions) {
            let desired = Point::from((x, y));
            if self
                .space
                .output_geometry(output)
                .map(|geometry| geometry.loc)
                != Some(desired)
            {
                self.space.map_output(output, desired);
            }
        }
        self.space.refresh();
        crate::wm::fixup_positions(self);
        self.write_monitors_snapshot();
    }

    fn connector_disconnected(
        &mut self,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        if let Some(pos) = device
            .non_desktop_connectors
            .iter()
            .position(|(handle, _)| *handle == connector.handle())
        {
            let _ = device.non_desktop_connectors.remove(pos);
            if let Some(leasing_state) = device.leasing_global.as_mut() {
                leasing_state.withdraw_connector(connector.handle());
            }
        } else {
            device.surfaces.remove(&crtc);

            let output = self
                .space
                .outputs()
                .find(|o| {
                    o.user_data()
                        .get::<UdevOutputId>()
                        .map(|id| id.device_id == node && id.crtc == crtc)
                        .unwrap_or(false)
                })
                .cloned();

            if let Some(output) = output {
                // Save the complete topology before removing the output. Windows
                // are temporarily placed by fixup_positions, then restored to
                // these absolute locations when the same connector returns.
                for current in self.space.outputs() {
                    if let Some(geometry) = self.space.output_geometry(current) {
                        self.output_positions
                            .insert(current.name().to_owned(), geometry.loc);
                    }
                }
                let output_name = output.name().to_owned();
                for window in self.space.elements().cloned().collect::<Vec<_>>() {
                    if self.space.outputs_for_element(&window).contains(&output) {
                        if let (Some(id), Some(location)) =
                            (window.id(), self.space.element_location(&window))
                        {
                            self.disconnected_window_locations
                                .insert(id, (output_name.clone(), location));
                        }
                    }
                }
                self.space.unmap_output(&output);
            }
        }

        let render_node = device.render_node.unwrap_or(self.backend_data.primary_gpu);
        let mut renderer = self
            .backend_data
            .gpus
            .single_renderer(&render_node)
            .unwrap();
        let _ = device.drm_output_manager.try_to_restore_modifiers::<_, OutputRenderElements<
            UdevRenderer<'_>,
            WindowRenderElement<UdevRenderer<'_>>,
        >>(
            &mut renderer,
            // Przywracamy tryb z czarną klatką; pełna lista elementów danego
            // wyjścia nie jest tu potrzebna.
            &DrmOutputRenderElements::default(),
        );

        // Keep the session usable on the remaining output, without forgetting
        // where windows belonged on the disconnected connector.
        crate::wm::compact_outputs(self);
        crate::wm::fixup_positions(self);
        // `compact_outputs` deliberately packs the remaining outputs to the
        // active desktop, so windows are visible while the connector is absent.
        // Their original output positions remain in `output_positions` and are
        // restored only when that connector comes back.
        //
        // `compact_outputs` celowo zwija pozostałe wyjścia do aktywnego pulpitu;
        // zapisane pozycje wrócą dopiero po ponownym podłączeniu.

        // The output left `Space`; refresh the Settings snapshot.
        //
        // Wyjście zniknęło z `Space`; odświeżamy migawkę Ustawień.
        self.write_monitors_snapshot();
    }

    fn device_changed(&mut self, node: DrmNode) {
        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        let scan_result = match device
            .drm_scanner
            .scan_connectors(device.drm_output_manager.device())
        {
            Ok(scan_result) => scan_result,
            Err(err) => {
                tracing::warn!(?err, "Failed to scan connectors");
                return;
            }
        };

        let mut connected = false;
        for event in scan_result {
            match event {
                DrmScanEvent::Connected {
                    connector,
                    crtc: Some(crtc),
                } => {
                    self.connector_connected(node, connector, crtc);
                    connected = true;
                }
                DrmScanEvent::Disconnected {
                    connector,
                    crtc: Some(crtc),
                } => {
                    self.connector_disconnected(node, connector, crtc);
                }
                _ => {}
            }
        }

        // Keep the saved layout (positions from Settings) and fix window coordinates.
        // Po powrocie monitora przywracamy układ WSZYSTKICH wyjść — inaczej ten,
        // który przetrwał odłączenie, zostałby spakowany w (0,0) przez
        // `compact_outputs` i ekrany zaczęłyby się nakładać (kopiowanie).
        if connected {
            self.restore_output_layout();
        } else {
            crate::wm::fixup_positions(self);
        }
        self.write_session_markers();
    }

    fn device_removed(&mut self, node: DrmNode) {
        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        let crtcs: Vec<_> = device
            .drm_scanner
            .crtcs()
            .map(|(info, crtc)| (info.clone(), crtc))
            .collect();

        for (connector, crtc) in crtcs {
            self.connector_disconnected(node, connector, crtc);
        }

        debug!("Surfaces dropped");

        // drop the backends on this side
        if let Some(mut backend_data) = self.backend_data.backends.remove(&node) {
            if let Some(mut leasing_global) = backend_data.leasing_global.take() {
                leasing_global.disable_global::<SeleneState<UdevData>>();
            }

            if let Some(render_node) = backend_data.render_node {
                self.backend_data.gpus.as_mut().remove_node(&render_node);
            }

            self.handle.remove(backend_data.registration_token);

            debug!("Dropping device");
        }

        crate::wm::compact_outputs(self);
        crate::wm::fixup_positions(self);
    }

    fn frame_finish(
        &mut self,
        dev_id: DrmNode,
        crtc: crtc::Handle,
        metadata: &mut Option<DrmEventMetadata>,
    ) {
        profiling::scope!("frame_finish", &format!("{crtc:?}"));

        let device_backend = match self.backend_data.backends.get_mut(&dev_id) {
            Some(backend) => backend,
            None => {
                error!("Trying to finish frame on non-existent backend {}", dev_id);
                return;
            }
        };

        let surface = match device_backend.surfaces.get_mut(&crtc) {
            Some(surface) => surface,
            None => {
                error!("Trying to finish frame on non-existent crtc {:?}", crtc);
                return;
            }
        };

        if let Some(timer_token) = surface.vblank_throttle_timer.take() {
            self.handle.remove(timer_token);
        }

        let output = if let Some(output) = self.space.outputs().find(|o| {
            o.user_data().get::<UdevOutputId>()
                == Some(&UdevOutputId {
                    device_id: surface.device_id,
                    crtc,
                })
        }) {
            output.clone()
        } else {
            // somehow we got called with an invalid output
            return;
        };

        let Some(frame_duration) = output
            .current_mode()
            .map(|mode| Duration::from_secs_f64(1_000f64 / mode.refresh as f64))
        else {
            return;
        };

        let tp = metadata.as_ref().and_then(|metadata| match metadata.time {
            smithay::backend::drm::DrmEventTime::Monotonic(tp) => tp.is_zero().not().then_some(tp),
            smithay::backend::drm::DrmEventTime::Realtime(_) => None,
        });

        let seq = metadata
            .as_ref()
            .map(|metadata| metadata.sequence)
            .unwrap_or(0);

        let (clock, flags) = if let Some(tp) = tp {
            (
                tp.into(),
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            )
        } else {
            (self.clock.now(), wp_presentation_feedback::Kind::Vsync)
        };

        let vblank_remaining_time = surface
            .last_presentation_time
            .map(|last_presentation_time| {
                frame_duration.saturating_sub(Time::elapsed(&last_presentation_time, clock))
            });

        if !surface.vrr_enabled {
            if let Some(vblank_remaining_time) = vblank_remaining_time {
                if vblank_remaining_time > frame_duration / 2 {
                    static WARN_ONCE: Once = Once::new();
                    WARN_ONCE.call_once(|| {
                        warn!("display running faster than expected, throttling vblanks and disabling HwClock")
                    });
                    let throttled_time = tp
                        .map(|tp| tp.saturating_add(vblank_remaining_time))
                        .unwrap_or(Duration::ZERO);
                    let throttled_metadata = DrmEventMetadata {
                        sequence: seq,
                        time: DrmEventTime::Monotonic(throttled_time),
                    };
                    let timer_token = self
                        .handle
                        .insert_source(
                            Timer::from_duration(vblank_remaining_time),
                            move |_, _, data| {
                                data.frame_finish(dev_id, crtc, &mut Some(throttled_metadata));
                                TimeoutAction::Drop
                            },
                        )
                        .expect("failed to register vblank throttle timer");
                    surface.vblank_throttle_timer = Some(timer_token);
                    return;
                }
            }
        }
        surface.last_presentation_time = Some(clock);
        surface.frame_pending = false;
        let had_pending_repaint = std::mem::take(&mut surface.repaint_requested_while_pending);
        let vrr_enabled = surface.vrr_enabled;

        let submit_result = surface
            .drm_output
            .frame_submitted()
            .map_err(Into::<SwapBuffersError>::into);

        let schedule_render = match submit_result {
            Ok(user_data) => {
                if let Some(mut feedback) = user_data.flatten() {
                    feedback.presented(clock, Refresh::fixed(frame_duration), seq as u64, flags);
                }

                true
            }
            Err(err) => {
                warn!("Error during rendering: {:?}", err);
                match err {
                    SwapBuffersError::AlreadySwapped => true,
                    // If the device has been deactivated do not reschedule, this will be done
                    // by session resume
                    SwapBuffersError::TemporaryFailure(err)
                        if matches!(
                            err.downcast_ref::<DrmError>(),
                            Some(&DrmError::DeviceInactive)
                        ) =>
                    {
                        false
                    }
                    SwapBuffersError::TemporaryFailure(err) => matches!(
                        err.downcast_ref::<DrmError>(),
                        Some(DrmError::Access(DrmAccessError {
                            source,
                            ..
                        })) if source.kind() == io::ErrorKind::PermissionDenied
                    ),
                    SwapBuffersError::ContextLost(err) => panic!("Rendering loop lost: {}", err),
                }
            }
        };

        if let Some(old_timer) = surface.repaint_timer.take() {
            self.handle.remove(old_timer);
        }

        if schedule_render {
            let next_frame_target = clock + frame_duration;

            if vrr_enabled {
                // W trybie VRR (Adaptive Sync / FreeSync / G-Sync) monitor odświeża
                // się na żądanie po flipie – nie wolno dokładać sztucznego opóźnienia
                // 0.6 * frame_duration. Jeśli gra już wysłała kolejną klatkę w locie,
                // renderujemy ją natychmiast; w przeciwnym razie czekamy na jej commit.
                if had_pending_repaint {
                    self.handle.insert_idle(move |data| {
                        data.render(dev_id, Some(crtc), data.clock.now());
                    });
                }
            } else {
                // Stałe odświeżanie: opóźnienie po VBlanku zmniejsza input lag
                // klientów sterowanych frame-callbackiem z ~2 klatek do ~1 klatki.
                let repaint_delay = Duration::from_secs_f64(frame_duration.as_secs_f64() * 0.6f64);
                trace!(
                    "scheduling repaint timer with delay {:?} on {:?}",
                    repaint_delay,
                    crtc
                );
                let timer = Timer::from_duration(repaint_delay);
                let token = self
                    .handle
                    .insert_source(timer, move |_, _, data| {
                        if let Some(s) = data
                            .backend_data
                            .backends
                            .get_mut(&dev_id)
                            .and_then(|b| b.surfaces.get_mut(&crtc))
                        {
                            s.repaint_timer = None;
                        }
                        data.render(dev_id, Some(crtc), next_frame_target);
                        TimeoutAction::Drop
                    })
                    .expect("failed to schedule frame timer");
                surface.repaint_timer = Some(token);
            }
        }
    }

    // If crtc is `Some()`, render it, else render all crtcs
    fn render(&mut self, node: DrmNode, crtc: Option<crtc::Handle>, frame_target: Time<Monotonic>) {
        let device_backend = match self.backend_data.backends.get_mut(&node) {
            Some(backend) => backend,
            None => {
                error!("Trying to render on non-existent backend {}", node);
                return;
            }
        };

        if let Some(crtc) = crtc {
            self.render_surface(node, crtc, frame_target);
        } else {
            let crtcs: Vec<_> = device_backend.surfaces.keys().copied().collect();
            for crtc in crtcs {
                self.render_surface(node, crtc, frame_target);
            }
        };
    }

    fn render_surface(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Time<Monotonic>) {
        profiling::scope!("render_surface", &format!("{crtc:?}"));

        let output = if let Some(output) = self.space.outputs().find(|o| {
            o.user_data().get::<UdevOutputId>()
                == Some(&UdevOutputId {
                    device_id: node,
                    crtc,
                })
        }) {
            output.clone()
        } else {
            // somehow we got called with an invalid output
            return;
        };

        self.pre_repaint(&output, frame_target);

        // Resolve the hover preview before borrowing the backend device: the
        // title lookup needs `&self`, which would conflict with `get_mut` below.
        //
        // Rozwiązujemy podgląd przed pożyczeniem urządzenia: szukanie po tytule
        // potrzebuje `&self`, co kłóciłoby się z `get_mut` poniżej.
        let preview_job = self
            .preview_jobs
            .iter()
            .position(|job| job.output == output.name())
            .map(|index| self.preview_jobs.remove(index));
        let preview_window = preview_job
            .as_ref()
            .and_then(|job| self.window_by_preview(&job.app_id, &job.title));

        let device = if let Some(device) = self.backend_data.backends.get_mut(&node) {
            device
        } else {
            return;
        };

        let surface = if let Some(surface) = device.surfaces.get_mut(&crtc) {
            surface
        } else {
            return;
        };

        // Jeśli page-flip DRM nadal czeka na VBlank, nie marnujemy przebiegu GPU
        // na kompozycję klatki, która i tak wyleciałaby na `AlreadySwapped`.
        if surface.frame_pending {
            surface.repaint_requested_while_pending = true;
            return;
        }
        if let Some(token) = surface.repaint_timer.take() {
            self.handle.remove(token);
        }

        let start = Instant::now();

        // Kursor ładujemy w skali całkowitej (ceil), a `MemoryRenderBuffer`
        // dostaje tę samą skalę — przy 125% źródło ma 2× pikseli i jest
        // zmniejszane do 1.25×, zamiast rozciągania 1× (rozmyty kursor).
        //
        // Load the cursor at the integer (ceil) scale and tag the buffer with it:
        // at 125% a 2× source is downsampled to 1.25× instead of upscaling 1×.
        let cursor_scale = output.current_scale().integer_scale().max(1);
        if self.backend_data.pointer_image.refresh() {
            self.backend_data.pointer_images.clear();
        }
        let (frame_idx, frame) = self
            .backend_data
            .pointer_image
            .get_image_ref(cursor_scale as u32, self.clock.now().into());

        let primary_gpu = self.backend_data.primary_gpu;
        let render_node = surface.render_node.unwrap_or(primary_gpu);
        let mut renderer = if primary_gpu == render_node {
            self.backend_data.gpus.single_renderer(&render_node)
        } else {
            let format = surface.drm_output.format();
            self.backend_data
                .gpus
                .renderer(&primary_gpu, &render_node, format)
        }
        .unwrap();

        let pointer_images = &mut self.backend_data.pointer_images;
        let pointer_image = pointer_images
            .iter()
            .find_map(|(idx, scale, texture)| {
                if *idx == frame_idx && *scale == cursor_scale {
                    Some(texture.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                let buffer = MemoryRenderBuffer::from_slice(
                    &frame.pixels_rgba,
                    Fourcc::Argb8888,
                    (frame.width as i32, frame.height as i32),
                    cursor_scale,
                    Transform::Normal,
                    None,
                );
                pointer_images.push((frame_idx, cursor_scale, buffer.clone()));
                buffer
            });

        let overview_state = self.overview.clone();
        let overview_view = overview_state.as_ref().filter(|view| view.output == output);
        let unresponsive_dialog = self.unresponsive.dialog.clone();
        let screenshot_job = self
            .screenshot_jobs
            .iter()
            .position(|job| job.output == output.name())
            .map(|index| self.screenshot_jobs.remove(index));
        let region = self.region_select.clone();
        // Keep frames coming while this output is being recorded.
        //
        // Utrzymujemy klatki, gdy to wyjście jest nagrywane.
        let recording = self
            .recording
            .as_ref()
            .is_some_and(|recorder| recorder.output == output.name());
        let record = self
            .recording
            .as_mut()
            .filter(|recorder| recorder.output == output.name());
        // A pending wlr-screencopy request for this output, if any.
        //
        // Oczekujące żądanie wlr-screencopy dla tego wyjścia, jeśli jest.
        let screencopy_job = self
            .screencopy
            .jobs
            .iter()
            .position(|job| job.output == output.name())
            .map(|index| self.screencopy.jobs.remove(index));

        let now_instant = Instant::now();
        let output_width_px = output.current_mode().map(|m| m.size.w).unwrap_or(1920);
        let workspace_slide_px = if let Some(tr) = self.workspace_transition {
            let offset = tr.offset_px(now_instant, output_width_px);
            if tr.is_finished(now_instant) {
                self.workspace_transition = None;
            }
            offset
        } else {
            0
        };
        crate::wm::workspace::prune_closing_windows(&mut self.closing_windows, now_instant);
        let animations_active = self.workspace_transition.is_some()
            || !self.closing_windows.is_empty()
            || self
                .space
                .elements()
                .any(|window| window.is_open_animating(now_instant));

        let result = render_surface(
            surface,
            &mut renderer,
            &self.space,
            &output,
            self.pointer.current_location(),
            &pointer_image,
            &mut self.backend_data.pointer_element,
            &self.dnd_icon,
            &mut self.cursor_status,
            self.focused_window,
            self.snap_preview,
            overview_view,
            unresponsive_dialog.as_ref(),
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
            &self.closing_windows,
        );
        let reschedule = match result {
            Ok((has_rendered, states)) => {
                if has_rendered {
                    surface.frame_pending = true;
                }
                let dmabuf_feedback = surface.dmabuf_feedback.clone();
                self.post_repaint(&output, frame_target, dmabuf_feedback, &states);
                // A clean frame is already on screen. Do not poll the DRM
                // output at refresh rate when there is no damage; the next
                // commit/input action calls `request_repaint` explicitly.
                false
            }
            Err(err) => {
                warn!("Error during rendering: {:#?}", err);
                match err {
                    SwapBuffersError::AlreadySwapped => {
                        surface.frame_pending = true;
                        surface.repaint_requested_while_pending = true;
                        false
                    }
                    SwapBuffersError::TemporaryFailure(err) => {
                        surface.frame_pending = false;
                        match err.downcast_ref::<DrmError>() {
                            Some(DrmError::DeviceInactive) => true,
                            Some(DrmError::Access(DrmAccessError { source, .. })) => {
                                source.kind() == io::ErrorKind::PermissionDenied
                            }
                            _ => false,
                        }
                    }
                    SwapBuffersError::ContextLost(err) => {
                        surface.frame_pending = false;
                        match err.downcast_ref::<DrmError>() {
                            Some(DrmError::TestFailed(_)) => {
                                // reset the complete state, disabling all connectors and planes in case we hit a test failed
                                // most likely we hit this after a tty switch when a foreign master changed CRTC <-> connector bindings
                                // and we run in a mismatch
                                device
                                    .drm_output_manager
                                    .device_mut()
                                    .reset_state()
                                    .expect("failed to reset drm device");
                                true
                            }
                            _ => panic!("Rendering loop lost: {}", err),
                        }
                    }
                }
            }
        };

        if reschedule || recording || animations_active {
            let output_refresh = match output.current_mode() {
                Some(mode) => mode.refresh,
                None => return,
            };

            // Retry only temporary backend failures, or keep the output alive
            // while recording. A clean idle frame does not need polling.
            let next_frame_target =
                frame_target + Duration::from_millis(1_000_000 / output_refresh as u64);
            let reschedule_timeout =
                Duration::from(next_frame_target).saturating_sub(self.clock.now().into());
            trace!(
                "reschedule repaint timer with delay {:?} on {:?}",
                reschedule_timeout,
                crtc,
            );
            let timer = Timer::from_duration(reschedule_timeout);
            self.handle
                .insert_source(timer, move |_, _, data| {
                    data.render(node, Some(crtc), next_frame_target);
                    TimeoutAction::Drop
                })
                .expect("failed to schedule frame timer");
        } else {
            let elapsed = start.elapsed();
            tracing::trace!(?elapsed, "rendered surface");
        }

        profiling::finish_frame!();
    }
}

#[allow(clippy::too_many_arguments)]
#[profiling::function]
fn render_surface<'a>(
    surface: &'a mut SurfaceData,
    renderer: &mut UdevRenderer<'a>,
    space: &Space<WindowElement>,
    output: &Output,
    pointer_location: Point<f64, Logical>,
    pointer_image: &MemoryRenderBuffer,
    pointer_element: &mut PointerElement,
    dnd_icon: &Option<DndIcon>,
    cursor_status: &mut CursorImageStatus,
    focused_window: Option<WindowId>,
    snap_preview: Option<Rectangle<i32, Logical>>,
    overview: Option<&crate::wm::OverviewState>,
    unresponsive: Option<&crate::wm::unresponsive::UnresponsiveDialog>,
    screenshot: Option<(&std::path::Path, Option<Rectangle<i32, Physical>>)>,
    region: Option<&crate::state::RegionSelect>,
    preview: Option<(u64, &std::path::Path, &WindowElement)>,
    record: Option<&mut crate::record::Recorder>,
    screencopy: Option<crate::handlers::screencopy::ScreencopyJob>,
    workspace_slide_px: i32,
    closing_windows: &[crate::wm::workspace::ClosingWindow],
) -> Result<(bool, RenderElementStates), SwapBuffersError> {
    let output_geometry = space.output_geometry(output).unwrap();
    let scale = Scale::from(output.current_scale().fractional_scale());

    let mut custom_elements: Vec<CustomRenderElements<_>> = Vec::new();

    if output_geometry.to_f64().contains(pointer_location) {
        let cursor_hotspot = if let CursorImageStatus::Surface(ref surface) = cursor_status {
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
        let cursor_pos = pointer_location - output_geometry.loc.to_f64();

        // set cursor
        pointer_element.set_buffer(pointer_image.clone());

        // draw the cursor as relevant
        {
            // reset the cursor if the surface is no longer alive
            let mut reset = false;
            if let CursorImageStatus::Surface(ref surface) = *cursor_status {
                reset = !surface.alive();
            }
            if reset {
                *cursor_status = CursorImageStatus::default_named();
            }

            pointer_element.set_status(cursor_status.clone());
        }

        custom_elements.extend(
            pointer_element.render_elements(
                renderer,
                (cursor_pos - cursor_hotspot.to_f64())
                    .to_physical(scale)
                    .to_i32_round(),
                scale,
                1.0,
            ),
        );

        // draw the dnd icon if applicable
        {
            if let Some(icon) = dnd_icon.as_ref() {
                let dnd_icon_pos = (cursor_pos + icon.offset.to_f64())
                    .to_physical(scale)
                    .to_i32_round();
                if icon.surface.alive() {
                    custom_elements.extend(AsRenderElements::<UdevRenderer<'a>>::render_elements(
                        &SurfaceTree::from_surface(&icon.surface),
                        renderer,
                        dnd_icon_pos,
                        scale,
                        1.0,
                    ));
                }
            }
        }
    }

    #[cfg(feature = "debug")]
    if let Some(element) = surface.fps_element.as_mut() {
        element.update_fps(surface.fps.avg().round() as u32);
        surface.fps.tick();
        custom_elements.push(CustomRenderElements::Fps(element.clone()));
    }

    let (elements, clear_color) = output_elements(
        output,
        space,
        custom_elements,
        ui::ui_elements(
            space,
            focused_window,
            output,
            snap_preview,
            unresponsive,
            renderer,
        ),
        overview,
        region,
        workspace_slide_px,
        closing_windows,
        renderer,
    );

    if let Some((path, crop)) = screenshot {
        // DRM (multi-GPU) readback is already top-down, so do not flip it.
        //
        // Odczyt DRM (multi-GPU) jest już od góry, więc go nie odwracamy.
        if let Err(err) =
            crate::screenshot::capture(renderer, output, &elements, clear_color, path, false, crop)
        {
            warn!(%err, path = %path.display(), "zrzut ekranu nie powiódł się");
        }
    }
    if let Some(recorder) = record {
        // DRM (multi-GPU) readback is already top-down.
        //
        // Odczyt DRM (multi-GPU) jest już od góry.
        recorder.capture_frame(renderer, output, &elements, clear_color, false);
    }
    if let Some(job) = screencopy {
        // DRM (multi-GPU) readback is already top-down.
        //
        // Odczyt DRM (multi-GPU) jest już od góry.
        job.render(renderer, output, &elements, clear_color, false);
    }
    if let Some((nonce, path, window)) = preview {
        // DRM (multi-GPU) readback is already top-down, so do not flip it.
        //
        // Odczyt DRM (multi-GPU) jest już od góry, więc go nie odwracamy.
        match crate::screenshot::capture_window(renderer, output, window, path, false) {
            Ok(()) => crate::screenshot::notify_preview(nonce, path),
            Err(err) => warn!(%err, "podgląd okna nie powiódł się"),
        }
    }

    let fullscreen = active_fullscreen_window(output, space).is_some();
    let want_vrr = vrr_should_enable(vrr_policy(), surface.vrr_support, fullscreen);
    if want_vrr != surface.vrr_enabled {
        let applied = surface
            .drm_output
            .with_compositor(|compositor| compositor.use_vrr(want_vrr));
        match applied {
            Ok(()) => {
                surface.vrr_enabled = want_vrr;
                info!(output = %output.name(), enabled = want_vrr, "przełączono VRR");
            }
            Err(err) => {
                debug!(output = %output.name(), ?err, "nie udało się przełączyć VRR");
            }
        }
    }

    let frame_mode = frame_flags_for(
        surface.disable_direct_scanout,
        surface.disable_hw_cursor,
        surface.vrr_enabled,
    );
    let (rendered, states) = surface
        .drm_output
        .render_frame(renderer, &elements, clear_color, frame_mode)
        .map(|render_frame_result| {
            // KMS bez syncobj (QXL/bochs w VM bez akceleracji 3D) nie
            // zagwarantuje, ze page-flip poczeka na koniec renderowania:
            // llvmpipe po glFlush rysuje jeszcze asynchronicznie, wiec flip
            // skanuje czesciowo narysowany bufor (mruganie / czarne pasy).
            // needs_sync() mowi, kiedy trzeba poczekac na fence EGL przed
            // queue_frame. Na GPU z syncobj (NVIDIA/AMD/Intel) fence jedzie
            // do KMS i czekanie nie jest potrzebne.
            if render_frame_result.needs_sync() {
                if let PrimaryPlaneElement::Swapchain(element) =
                    &render_frame_result.primary_element
                {
                    if element.sync.wait().is_err() {
                        warn!("przerwano czekanie na fence klatki - pomijam");
                    }
                }
            }
            (!render_frame_result.is_empty, render_frame_result.states)
        })
        .map_err(|err| match err {
            smithay::backend::drm::compositor::RenderFrameError::PrepareFrame(err) => {
                SwapBuffersError::from(err)
            }
            smithay::backend::drm::compositor::RenderFrameError::RenderFrame(
                OutputDamageTrackerError::Rendering(err),
            ) => SwapBuffersError::from(err),
            _ => unreachable!(),
        })?;

    update_primary_scanout_output(space, output, dnd_icon, cursor_status, &states);

    if rendered {
        let output_presentation_feedback = take_presentation_feedback(output, space, &states);
        surface
            .drm_output
            .queue_frame(Some(output_presentation_feedback))
            .map_err(Into::<SwapBuffersError>::into)?;
    }

    Ok((rendered, states))
}

/// Polityka VRR (Adaptive Sync / FreeSync / G-Sync):
/// domyślnie włączane bez modesetu na pełnym ekranie (`SELENE_VRR=off|fullscreen|always`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VrrPolicy {
    Off,
    Fullscreen,
    Always,
}

fn vrr_policy() -> VrrPolicy {
    static POLICY: std::sync::OnceLock<VrrPolicy> = std::sync::OnceLock::new();
    *POLICY.get_or_init(
        || match std::env::var("SELENE_VRR").ok().as_deref().map(str::trim) {
            Some("0" | "off" | "OFF" | "false" | "FALSE") => VrrPolicy::Off,
            Some("1" | "always" | "ALWAYS" | "on" | "ON" | "true" | "TRUE") => VrrPolicy::Always,
            _ => VrrPolicy::Fullscreen,
        },
    )
}

fn vrr_should_enable(policy: VrrPolicy, support: VrrSupport, fullscreen: bool) -> bool {
    match policy {
        VrrPolicy::Off => false,
        VrrPolicy::Fullscreen => fullscreen && matches!(support, VrrSupport::Supported),
        VrrPolicy::Always => {
            matches!(support, VrrSupport::Supported | VrrSupport::RequiresModeset)
        }
    }
}

/// Flagi skanowania płaszczyzn DRM: nawet przy wyłączonym direct scanout
/// zachowujemy sprzętową płaszczyznę kursora (`ALLOW_CURSOR_PLANE_SCANOUT`),
/// chyba że wyłączono ją jawnie przez `SELENE_DISABLE_HW_CURSOR=1`.
fn frame_flags_for(
    disable_direct_scanout: bool,
    disable_hw_cursor: bool,
    vrr_enabled: bool,
) -> FrameFlags {
    let mut flags = if disable_direct_scanout {
        FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
    } else {
        FrameFlags::DEFAULT
    };
    if disable_hw_cursor {
        flags.remove(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT);
    }
    if vrr_enabled {
        flags.insert(FrameFlags::SKIP_CURSOR_ONLY_UPDATES);
    }
    flags
}

/// Skala UI wyjścia: `SELENE_SCALE` (nadpisanie do testów) → `displays.conf`.
///
/// `None` = skala natywna (1.0), czyli brak jawnego `OutputScale`.
///
/// Output UI scale: `SELENE_SCALE` (test override) → `displays.conf` → native.
fn ui_scale(output: &str) -> Option<OutputScale> {
    let from_env = std::env::var("SELENE_SCALE")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|scale| scale.is_finite() && (0.5..=4.0).contains(scale));
    from_env
        .or_else(|| libluna_core::display::DisplaySettings::load().scale_for(output))
        .map(OutputScale::Fractional)
}

/// Buduje neutralną lub ciepłą rampę gamma (`size` wpisów na kanał).
///
/// `strength` = 0 daje idealną przekątną (brak zmiany kolorów), a 1 najmocniej
/// tłumi kanał niebieski. Wartości mają pełny zakres 16 bitów na kanał.
fn gamma_ramp(size: u32, strength: f64) -> (Vec<u16>, Vec<u16>, Vec<u16>) {
    let n = size as usize;
    let mut red = vec![0u16; n];
    let mut green = vec![0u16; n];
    let mut blue = vec![0u16; n];
    if n == 0 {
        return (red, green, blue);
    }
    let strength = strength.clamp(0.0, 1.0);
    let last = (n - 1).max(1) as f64;
    for i in 0..n {
        let level = i as f64 / last * 65535.0;
        red[i] = level.round() as u16;
        green[i] = (level * (1.0 - 0.10 * strength)).round() as u16;
        blue[i] = (level * (1.0 - 0.38 * strength)).round() as u16;
    }
    (red, green, blue)
}

/// Wyznacza pozycje wyjść po zmianie topologii.
///
/// Kolejność: zapisana pozycja z Ustawień (`displays.conf`), potem pozycja
/// zapamiętana przed odłączeniem, a wyjścia bez pozycji lub kolidujące z już
/// ułożonymi są dokładane poziomo z prawej. Przy jednym monitorze wynikiem
/// zawsze jest `(0,0)`.
///
/// Computes output positions after a topology change without creating overlaps
/// (mirroring). Saved Settings positions win, then remembered ones; the rest are
/// appended horizontally; a single output always returns to `(0,0)`.
fn restored_output_positions(
    outputs: &[(String, (i32, i32))],
    saved: &HashMap<String, (i32, i32)>,
    remembered: &HashMap<String, (i32, i32)>,
) -> Vec<(i32, i32)> {
    if outputs.is_empty() {
        return Vec::new();
    }
    if outputs.len() == 1 {
        return vec![(0, 0)];
    }
    let mut result: Vec<Option<(i32, i32)>> = vec![None; outputs.len()];
    let mut placed: Vec<(i32, i32, i32, i32)> = Vec::new();
    let mut pending = Vec::new();
    for (index, (name, (width, height))) in outputs.iter().enumerate() {
        let desired = saved
            .get(name)
            .copied()
            .or_else(|| remembered.get(name).copied());
        if let Some((x, y)) = desired {
            let overlaps = placed.iter().any(|&(px, py, pw, ph)| {
                x < px + pw && x + width > px && y < py + ph && y + height > py
            });
            if !overlaps {
                result[index] = Some((x, y));
                placed.push((x, y, *width, *height));
                continue;
            }
        }
        pending.push((index, *width, *height));
    }
    let mut next_x = placed
        .iter()
        .map(|&(x, _, width, _)| x + width)
        .max()
        .unwrap_or(0);
    for (index, width, height) in pending {
        result[index] = Some((next_x, 0));
        placed.push((next_x, 0, width, height));
        next_x += width;
    }
    result
        .into_iter()
        .map(|position| position.unwrap_or((0, 0)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        frame_flags_for, gamma_ramp, restored_output_positions, vrr_should_enable, VrrPolicy,
    };
    use smithay::backend::drm::{compositor::FrameFlags, VrrSupport};
    use std::collections::HashMap;

    #[test]
    fn hw_cursor_plane_stays_enabled_without_direct_scanout() {
        let normal = frame_flags_for(false, false, false);
        assert!(normal.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
        assert!(normal.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT));

        let no_ds = frame_flags_for(true, false, false);
        assert!(no_ds.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
        assert!(!no_ds.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT));

        let no_cursor = frame_flags_for(false, true, false);
        assert!(!no_cursor.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));

        let vrr = frame_flags_for(false, false, true);
        assert!(vrr.contains(FrameFlags::SKIP_CURSOR_ONLY_UPDATES));
    }

    #[test]
    fn vrr_fullscreen_policy_avoids_modeset_and_desktop_flicker() {
        assert!(!vrr_should_enable(
            VrrPolicy::Fullscreen,
            VrrSupport::Supported,
            false
        ));
        assert!(vrr_should_enable(
            VrrPolicy::Fullscreen,
            VrrSupport::Supported,
            true
        ));
        assert!(!vrr_should_enable(
            VrrPolicy::Fullscreen,
            VrrSupport::RequiresModeset,
            true
        ));
        assert!(vrr_should_enable(
            VrrPolicy::Always,
            VrrSupport::RequiresModeset,
            false
        ));
        assert!(!vrr_should_enable(
            VrrPolicy::Off,
            VrrSupport::Supported,
            true
        ));
    }

    #[test]
    fn restored_layout_keeps_monitors_side_by_side_after_reconnect() {
        let outputs = vec![
            ("HDMI-A-1".to_owned(), (1600, 900)),
            ("DP-1".to_owned(), (1920, 1080)),
        ];
        let mut saved = HashMap::new();
        saved.insert("HDMI-A-1".to_owned(), (1920, 0));
        saved.insert("DP-1".to_owned(), (0, 0));
        let remembered = HashMap::new();
        let positions = restored_output_positions(&outputs, &saved, &remembered);
        assert_eq!(positions, vec![(1920, 0), (0, 0)]);
    }

    #[test]
    fn restored_layout_never_overlaps_or_mirrors() {
        let outputs = vec![
            ("A".to_owned(), (1920, 1080)),
            ("B".to_owned(), (1600, 900)),
        ];
        let mut saved = HashMap::new();
        saved.insert("A".to_owned(), (0, 0));
        saved.insert("B".to_owned(), (0, 0));
        let positions = restored_output_positions(&outputs, &saved, &HashMap::new());
        assert_eq!(positions, vec![(0, 0), (1920, 0)]);
    }

    #[test]
    fn restored_layout_uses_remembered_and_single_monitor_origin() {
        let outputs = vec![
            ("A".to_owned(), (1920, 1080)),
            ("B".to_owned(), (1600, 900)),
        ];
        let mut remembered = HashMap::new();
        remembered.insert("A".to_owned(), (0, 0));
        remembered.insert("B".to_owned(), (1920, 0));
        let positions = restored_output_positions(&outputs, &HashMap::new(), &remembered);
        assert_eq!(positions, vec![(0, 0), (1920, 0)]);

        let single = vec![("HDMI-A-1".to_owned(), (1600, 900))];
        let mut saved = HashMap::new();
        saved.insert("HDMI-A-1".to_owned(), (1920, 0));
        assert_eq!(
            restored_output_positions(&single, &saved, &HashMap::new()),
            vec![(0, 0)]
        );
    }

    #[test]
    fn neutral_gamma_is_identity() {
        let (r, g, b) = gamma_ramp(256, 0.0);
        assert_eq!(r, g);
        assert_eq!(g, b);
        assert_eq!(r[0], 0);
        assert_eq!(r[255], 65535);
    }

    #[test]
    fn warm_gamma_reduces_blue_most() {
        let (r, g, b) = gamma_ramp(256, 0.6);
        assert_eq!(r[0], 0);
        assert_eq!(r[255], 65535);
        assert!(b[128] < g[128], "niebieski powinien być najciemniejszy");
        assert!(
            g[128] <= r[128],
            "zielony nie powinien przebijać czerwonego"
        );
        assert!(b[255] < 65535);
    }
}
