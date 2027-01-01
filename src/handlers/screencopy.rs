//! `zwlr_screencopy_v1` — copying the composed screen into client buffers.
//!
//! `grim`, `wf-recorder`, `wl-screenrec` and OBS's wlroots capture source all
//! speak this protocol. Implementing it (shared memory, Xrgb8888/Argb8888,
//! full output or region) is what lets those tools work at all; without it the
//! xdg-desktop-portal has no pixels to forward either.
//!
//! `zwlr_screencopy_v1` — kopiowanie złożonego ekranu do buforów klienta.
//! Dzięki temu działają `grim`, `wf-recorder`, `wl-screenrec` i źródło
//! wlroots w OBS-ie. Obsługujemy `wl_shm` (`Xrgb8888`/`Argb8888`), całe wyjście
//! i wycinek.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

use smithay::{
    backend::renderer::{
        gles::GlesTexture, Color32F, ExportMem, ImportAll, ImportMem, Offscreen, Renderer,
    },
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1 as manager,
        },
        wayland_server::{
            backend::ObjectId,
            protocol::{wl_buffer, wl_output, wl_shm},
            Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
    utils::{Physical, Rectangle},
};
use tracing::warn;

use crate::{
    render::OutputRenderElements,
    screenshot::CapturedFrame,
    state::{Backend, SeleneState},
    wm::{rounded::AsGlesRenderer, WindowRenderElement},
};

/// Per-`wl_output` resources and the queue of frames waiting for a render pass.
///
/// Zasoby `wl_output` i kolejka klatek czekających na render.
#[derive(Debug, Default)]
pub struct ScreencopyState {
    outputs: HashMap<ObjectId, WeakOutput>,
    /// Copy requests waiting for the next frame of their output.
    ///
    /// Żądania kopiowania czekające na kolejną klatkę swojego wyjścia.
    pub jobs: Vec<ScreencopyJob>,
}

impl ScreencopyState {
    /// Creates the `zwlr_screencopy_manager_v1` global (version 3).
    ///
    /// Tworzy global `zwlr_screencopy_manager_v1` (wersja 3).
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<manager::ZwlrScreencopyManagerV1, ()> + 'static,
    {
        dh.create_global::<D, manager::ZwlrScreencopyManagerV1, ()>(3, ());
        Self::default()
    }

    /// Remembers which `Output` a client's `wl_output` refers to.
    ///
    /// Zapamiętuje, do którego `Output` odnosi się `wl_output` klienta.
    pub fn track(&mut self, output: Output, wl_output: &wl_output::WlOutput) {
        self.outputs.insert(wl_output.id(), output.downgrade());
        // Clients come and go; drop outputs that no longer exist.
        //
        // Klienci przychodzą i odchodzą; usuwamy wyjścia, których już nie ma.
        self.outputs.retain(|_, weak| weak.upgrade().is_some());
    }

    fn output_for(&self, wl_output: &wl_output::WlOutput) -> Option<Output> {
        self.outputs
            .get(&wl_output.id())
            .and_then(|weak| weak.upgrade())
    }
}

/// Data attached to one `zwlr_screencopy_frame_v1` resource.
///
/// Dane przypięte do zasobu `zwlr_screencopy_frame_v1`.
#[derive(Debug)]
pub struct FrameData {
    output: Option<Output>,
    region: Option<Rectangle<i32, Physical>>,
    width: u32,
    height: u32,
    used: AtomicBool,
}

impl FrameData {
    fn dead() -> Self {
        Self {
            output: None,
            region: None,
            width: 0,
            height: 0,
            used: AtomicBool::new(true),
        }
    }
}

/// A copy request that will be fulfilled during the next render pass.
///
/// Żądanie kopiowania zrealizowane w trakcie najbliższego renderu.
#[derive(Debug)]
pub struct ScreencopyJob {
    /// Output name the client asked about.
    pub output: String,
    frame: frame::ZwlrScreencopyFrameV1,
    buffer: wl_buffer::WlBuffer,
    /// Region relative to the output, in physical pixels (`None` = full output).
    pub region: Option<Rectangle<i32, Physical>>,
    width: u32,
    height: u32,
    with_damage: bool,
}

impl ScreencopyJob {
    /// Renders the current frame into the client buffer and sends `ready`.
    ///
    /// Renderuje bieżącą klatkę do bufora klienta i wysyła `ready`.
    pub fn render<R>(
        self,
        renderer: &mut R,
        output: &Output,
        elements: &[OutputRenderElements<R, WindowRenderElement<R>>],
        clear_color: Color32F,
        flip_readback: bool,
    ) where
        R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<GlesTexture> + AsGlesRenderer,
        R::TextureId: Clone + Send + 'static,
    {
        match crate::screenshot::capture_rgba(
            renderer,
            output,
            elements,
            clear_color,
            flip_readback,
            self.region,
        ) {
            Ok(frame) => self.finish(frame),
            Err(err) => {
                warn!(%err, "screencopy: nie można przechwycić klatki");
                let _ = self.frame.send_event(frame::Event::Failed);
            }
        }
    }

    fn finish(self, captured: CapturedFrame) {
        let written =
            smithay::wayland::shm::with_buffer_contents_mut(&self.buffer, |ptr, len, info| {
                let width = captured.width as usize;
                let height = captured.height as usize;
                if info.width as u32 != captured.width || info.height as u32 != captured.height {
                    return false;
                }
                let stride = info.stride.max(0) as usize;
                let offset = info.offset.max(0) as usize;
                let row_bytes = width * 4;
                if ptr.is_null() || offset + stride.saturating_mul(height) > len {
                    return false;
                }
                // SAFETY: the shared mapping is valid for the duration of the
                // closure; we only write within the validated stride/height.
                //
                // BEZPIECZEŃSTWO: mapowanie jest ważne przez czas trwania
                // domknięcia; piszemy wyłącznie w zweryfikowanym zakresie.
                unsafe {
                    for row in 0..height {
                        let src = &captured.rgba[row * row_bytes..(row + 1) * row_bytes];
                        let dst = ptr.add(offset + row * stride);
                        for x in 0..width {
                            let pixel = &src[x * 4..x * 4 + 4];
                            // wl_shm Xrgb8888/Argb8888 is B,G,R,X in memory.
                            *dst.add(x * 4) = pixel[2];
                            *dst.add(x * 4 + 1) = pixel[1];
                            *dst.add(x * 4 + 2) = pixel[0];
                            *dst.add(x * 4 + 3) = 0xff;
                        }
                    }
                }
                true
            })
            .unwrap_or(false);

        if !written {
            let _ = self.frame.send_event(frame::Event::Failed);
            return;
        }

        if self.with_damage && self.frame.version() >= 2 {
            let _ = self.frame.send_event(frame::Event::Damage {
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            });
        }
        let _ = self.frame.send_event(frame::Event::Flags {
            flags: WEnum::Value(frame::Flags::empty()),
        });
        let (sec, nsec) = monotonic_now();
        let _ = self.frame.send_event(frame::Event::Ready {
            tv_sec_hi: (sec >> 32) as u32,
            tv_sec_lo: (sec & 0xffff_ffff) as u32,
            tv_nsec: nsec as u32,
        });
    }
}

fn monotonic_now() -> (u64, u64) {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (ts.tv_sec.max(0) as u64, ts.tv_nsec.max(0) as u64)
}

/// Size of the copied image after clipping `region` to the output.
///
/// Rozmiar kopiowanego obrazu po przycięciu `region` do wyjścia.
fn clipped_size(
    size: (i32, i32),
    region: Option<Rectangle<i32, Physical>>,
) -> Option<(u32, u32, Option<Rectangle<i32, Physical>>)> {
    let (ow, oh) = size;
    match region {
        None => (ow > 0 && oh > 0).then_some((ow as u32, oh as u32, None)),
        Some(r) => {
            let x0 = r.loc.x.max(0).min(ow);
            let y0 = r.loc.y.max(0).min(oh);
            let x1 = r.loc.x.saturating_add(r.size.w).clamp(0, ow);
            let y1 = r.loc.y.saturating_add(r.size.h).clamp(0, oh);
            let w = x1 - x0;
            let h = y1 - y0;
            (w > 0 && h > 0).then_some((
                w as u32,
                h as u32,
                Some(Rectangle::new((x0, y0).into(), (w, h).into())),
            ))
        }
    }
}

impl<BackendData: Backend + 'static> GlobalDispatch<manager::ZwlrScreencopyManagerV1, ()>
    for SeleneState<BackendData>
{
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &smithay::reexports::wayland_server::Client,
        resource: New<manager::ZwlrScreencopyManagerV1>,
        _data: &(),
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl<BackendData: Backend + 'static> Dispatch<manager::ZwlrScreencopyManagerV1, ()>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &smithay::reexports::wayland_server::Client,
        _resource: &manager::ZwlrScreencopyManagerV1,
        request: manager::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => init_frame(state, data_init, frame, overlay_cursor != 0, output, None),
            manager::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => init_frame(
                state,
                data_init,
                frame,
                overlay_cursor != 0,
                output,
                Some(Rectangle::new((x, y).into(), (width, height).into())),
            ),
            manager::Request::Destroy => {}
            _ => {}
        }
    }
}

fn init_frame<BackendData: Backend + 'static>(
    state: &mut SeleneState<BackendData>,
    data_init: &mut smithay::reexports::wayland_server::DataInit<'_, SeleneState<BackendData>>,
    id: New<frame::ZwlrScreencopyFrameV1>,
    overlay_cursor: bool,
    wl_output: wl_output::WlOutput,
    region: Option<Rectangle<i32, Physical>>,
) {
    let _ = overlay_cursor;
    let Some(output) = state.screencopy.output_for(&wl_output) else {
        let resource = data_init.init(id, FrameData::dead());
        let _ = resource.send_event(frame::Event::Failed);
        return;
    };
    let Some(mode) = output.current_mode() else {
        let resource = data_init.init(id, FrameData::dead());
        let _ = resource.send_event(frame::Event::Failed);
        return;
    };
    let Some((width, height, clipped)) = clipped_size((mode.size.w, mode.size.h), region) else {
        let resource = data_init.init(id, FrameData::dead());
        let _ = resource.send_event(frame::Event::Failed);
        return;
    };
    let data = FrameData {
        output: Some(output),
        region: clipped,
        width,
        height,
        used: AtomicBool::new(false),
    };
    let resource = data_init.init(id, data);
    let _ = resource.send_event(frame::Event::Buffer {
        format: WEnum::Value(wl_shm::Format::Xrgb8888),
        width,
        height,
        stride: width.saturating_mul(4),
    });
    if resource.version() >= 3 {
        let _ = resource.send_event(frame::Event::BufferDone);
    }
}

impl<BackendData: Backend + 'static> Dispatch<frame::ZwlrScreencopyFrameV1, FrameData>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &smithay::reexports::wayland_server::Client,
        resource: &frame::ZwlrScreencopyFrameV1,
        request: frame::Request,
        data: &FrameData,
        _dh: &DisplayHandle,
        _data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            frame::Request::Copy { buffer } => copy(state, resource, data, buffer, false),
            frame::Request::CopyWithDamage { buffer } => copy(state, resource, data, buffer, true),
            frame::Request::Destroy => {}
            _ => {}
        }
    }
}

fn copy<BackendData: Backend + 'static>(
    state: &mut SeleneState<BackendData>,
    resource: &frame::ZwlrScreencopyFrameV1,
    data: &FrameData,
    buffer: wl_buffer::WlBuffer,
    with_damage: bool,
) {
    // The protocol allows a frame to be copied exactly once.
    //
    // Protokół pozwala skopiować klatkę dokładnie raz.
    if data.used.swap(true, Ordering::SeqCst) {
        let _ = resource.send_event(frame::Event::Failed);
        return;
    }
    let Some(output) = data.output.clone() else {
        let _ = resource.send_event(frame::Event::Failed);
        return;
    };

    let info = smithay::wayland::shm::with_buffer_contents(&buffer, |_ptr, len, info| {
        (
            info.offset,
            info.width,
            info.height,
            info.stride,
            info.format,
            len,
        )
    });
    let Ok((offset, width, height, stride, format, len)) = info else {
        let _ = resource.send_event(frame::Event::Failed);
        return;
    };
    let expected_stride = (data.width as i32).saturating_mul(4);
    let format_ok = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
    let fits = offset >= 0
        && stride >= expected_stride
        && (offset as usize)
            .saturating_add((stride.max(0) as usize).saturating_mul(height.max(0) as usize))
            <= len;
    if width != data.width as i32 || height != data.height as i32 || !format_ok || !fits {
        let _ = resource.send_event(frame::Event::Failed);
        return;
    }

    state.screencopy.jobs.push(ScreencopyJob {
        output: output.name().to_owned(),
        frame: resource.clone(),
        buffer,
        region: data.region,
        width: data.width,
        height: data.height,
        with_damage,
    });
    // Ask the output to produce a fresh frame for this copy.
    //
    // Prosimy wyjście o świeżą klatkę dla tego kopiowania.
    state.backend_data.reset_buffers(&output);
    state.backend_data.request_repaint(&output);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_is_clipped_to_the_output() {
        let size = (100, 50);
        assert_eq!(clipped_size(size, None), Some((100, 50, None)));
        let region =
            |x, y, w, h| clipped_size(size, Some(Rectangle::new((x, y).into(), (w, h).into())));
        assert_eq!(
            region(0, 0, 100, 50),
            Some((
                100,
                50,
                Some(Rectangle::new((0, 0).into(), (100, 50).into()))
            ))
        );
        assert_eq!(
            region(-10, -10, 20, 20),
            Some((10, 10, Some(Rectangle::new((0, 0).into(), (10, 10).into()))))
        );
        assert_eq!(
            region(90, 40, 100, 100).map(|(w, h, _)| (w, h)),
            Some((10, 10))
        );
        assert_eq!(region(200, 200, 10, 10), None);
    }
}
