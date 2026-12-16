// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

//! Delegate the rendering to the [`i_slint_renderer_software::SoftwareRenderer`]

use core::num::NonZeroU32;
use core::ops::DerefMut;
use i_slint_core::graphics::Rgb8Pixel;
use i_slint_core::platform::PlatformError;
use i_slint_core::renderer::DrawOutcome;
pub use i_slint_renderer_software::SoftwareRenderer;
use i_slint_renderer_software::{PremultipliedRgbaColor, RepaintBufferType, TargetPixel};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use winit::event_loop::ActiveEventLoop;

use super::WinitCompatibleRenderer;

pub struct WinitSoftwareRenderer {
    renderer: SoftwareRenderer,
    _context: RefCell<Option<softbuffer::Context<Arc<winit::window::Window>>>>,
    surface: RefCell<
        Option<softbuffer::Surface<Arc<winit::window::Window>, Arc<winit::window::Window>>>,
    >,
    /// MeatShell patch: set when the native window was hidden/occluded
    /// (minimised). On Windows the surface behind the window is dropped and
    /// comes back empty, so the next frame must repaint the whole window
    /// instead of trusting the buffer age. Cleared once a frame has been
    /// rendered with full damage.
    force_full_repaint: Cell<bool>,
    /// MeatShell patch: when the native window was last invalidated by
    /// `occluded()`. Frames keep repainting in full for a short moment after
    /// that, so that a frame landing in the middle of the restore animation does
    /// not leave the rest of the surface unpainted.
    occluded_at: Cell<Option<std::time::Instant>>,
    /// MeatShell patch (Windows): on-screen area of the window at the time the
    /// last frame was painted in full. Pixels outside the monitors are never
    /// written by GDI, so a frame is forced when more of the window becomes
    /// visible than was covered by that full frame.
    last_full_visible: Cell<u64>,
    /// MeatShell patch (Windows): when the previous frame was rendered, to spot
    /// a frame that was requested after an idle period.
    last_frame: Cell<std::time::Instant>,
}

#[repr(transparent)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct SoftBufferPixel(pub u32);

impl From<SoftBufferPixel> for PremultipliedRgbaColor {
    #[inline]
    fn from(pixel: SoftBufferPixel) -> Self {
        let v = pixel.0;
        PremultipliedRgbaColor {
            red: (v >> 16) as u8,
            green: (v >> 8) as u8,
            blue: v as u8,
            alpha: (v >> 24) as u8,
        }
    }
}

impl From<PremultipliedRgbaColor> for SoftBufferPixel {
    #[inline]
    fn from(pixel: PremultipliedRgbaColor) -> Self {
        Self(
            (pixel.alpha as u32) << 24
                | ((pixel.red as u32) << 16)
                | ((pixel.green as u32) << 8)
                | (pixel.blue as u32),
        )
    }
}

impl TargetPixel for SoftBufferPixel {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let mut x = PremultipliedRgbaColor::from(*self);
        x.blend(color);
        *self = x.into();
    }

    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self(0xff000000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    fn background() -> Self {
        Self(0)
    }
}

/// MeatShell patch: how many pixels of the window are currently covered by a monitor.
/// `u64::MAX` when the geometry cannot be queried, so that it never looks like the
/// window had shrunk.
#[cfg(target_os = "windows")]
fn on_screen_area(window: &winit::window::Window) -> u64 {
    let Ok(position) = window.outer_position() else {
        return u64::MAX;
    };
    let monitors = window.available_monitors();
    let size = window.outer_size();
    let (left, top) = (position.x as i64, position.y as i64);
    let (right, bottom) = (left + size.width as i64, top + size.height as i64);
    monitors
        .map(|monitor| {
            let origin = monitor.position();
            let extent = monitor.size();
            let (m_left, m_top) = (origin.x as i64, origin.y as i64);
            let (m_right, m_bottom) =
                (m_left + extent.width as i64, m_top + extent.height as i64);
            let width = (right.min(m_right) - left.max(m_left)).max(0);
            let height = (bottom.min(m_bottom) - top.max(m_top)).max(0);
            (width * height) as u64
        })
        .sum()
}

impl WinitSoftwareRenderer {
    pub fn new_suspended(
        _shared_backend_data: &Rc<crate::SharedBackendData>,
    ) -> Result<Box<dyn WinitCompatibleRenderer>, PlatformError> {
        Ok(Box::new(Self {
            renderer: SoftwareRenderer::new(),
            _context: RefCell::new(None),
            surface: RefCell::new(None),
            force_full_repaint: Cell::new(true),
            occluded_at: Cell::new(None),
            last_full_visible: Cell::new(0),
            last_frame: Cell::new(std::time::Instant::now()),
        }))
    }
}

impl super::WinitCompatibleRenderer for WinitSoftwareRenderer {
    fn render(&self, window: &i_slint_core::api::Window) -> Result<DrawOutcome, PlatformError> {
        let size = window.size();

        let Some((width, height)) = size.width.try_into().ok().zip(size.height.try_into().ok())
        else {
            // Nothing to render
            return Ok(DrawOutcome::Success);
        };

        let mut borrowed_surface = self.surface.borrow_mut();
        let Some(surface) = borrowed_surface.as_mut() else {
            // Nothing to render
            return Ok(DrawOutcome::Success);
        };

        let winit_window = surface.window().clone();

        // MeatShell patch: while the window is minimised there is nothing to
        // present (Windows reports a minimised window as a tiny non-zero size
        // such as 160x28). Skip the frame without consuming the pending full
        // repaint, so the first frame after restore repaints the whole window.
        if winit_window.is_minimized().unwrap_or(false) {
            return Ok(DrawOutcome::Success);
        }

        surface
            .resize(width, height)
            .map_err(|e| format!("Error resizing softbuffer surface: {e}"))?;

        let mut target_buffer = surface
            .buffer_mut()
            .map_err(|e| format!("Error retrieving softbuffer rendering buffer: {e}"))?;

        let age = target_buffer.age();

        // MeatShell patch (Windows): GDI output is clipped to the part of the window that is
        // on screen, and DWM keeps no pixels for the clipped part. After a minimise/restore
        // the surface starts out empty, so a window restored with a part of it off screen
        // only gets that visible part painted; dragging it back on screen then shows the
        // formerly hidden part as transparent, because nothing invalidates it and partial
        // rendering never touches it again. Repaint in full whenever the on-screen area of
        // the window has grown since the last full frame.
        //
        // A frame that follows a long pause gets the same treatment: nothing animating asked
        // for it, so the system did (the window was exposed, unlocked, the display came back),
        // and the surface may have been dropped without any event reaching us. One full frame
        // after an idle period is cheap next to chasing every such case.
        #[cfg(target_os = "windows")]
        let (visible_now, after_idle) = {
            let now = std::time::Instant::now();
            let idle = now.saturating_duration_since(self.last_frame.get());
            self.last_frame.set(now);
            (on_screen_area(&winit_window), idle > std::time::Duration::from_secs(2))
        };
        #[cfg(not(target_os = "windows"))]
        let (visible_now, after_idle) = (u64::MAX, false);

        // MeatShell patch: honour an occlusion invalidation over the buffer age.
        let since_occluded = self
            .occluded_at
            .get()
            .map(|at| std::time::Instant::now().saturating_duration_since(at));
        let force_full = self.force_full_repaint.replace(false)
            || since_occluded.is_some_and(|d| d < std::time::Duration::from_millis(500));
        let full_frame = force_full
            || after_idle
            || visible_now > self.last_full_visible.get()
            || !matches!(age, 1 | 2);
        if full_frame {
            self.last_full_visible.set(visible_now);
        }
        self.renderer.set_repaint_buffer_type(if full_frame {
            RepaintBufferType::NewBuffer
        } else {
            match age {
                1 => RepaintBufferType::ReusedBuffer,
                2 => RepaintBufferType::SwappedBuffers,
                _ => RepaintBufferType::NewBuffer,
            }
        });

        let region = if std::env::var_os("SLINT_LINE_BY_LINE").is_none() {
            let buffer: &mut [SoftBufferPixel] =
                bytemuck::cast_slice_mut(target_buffer.deref_mut());
            self.renderer.render(buffer, width.get() as usize)
        } else {
            // SLINT_LINE_BY_LINE is set and this is a debug mode where we also render in a Rgb565Pixel
            struct FrameBuffer<'a> {
                buffer: &'a mut [u32],
                line: Vec<i_slint_renderer_software::Rgb565Pixel>,
            }
            impl i_slint_renderer_software::LineBufferProvider for FrameBuffer<'_> {
                type TargetPixel = i_slint_renderer_software::Rgb565Pixel;
                fn process_line(
                    &mut self,
                    line: usize,
                    range: core::ops::Range<usize>,
                    render_fn: impl FnOnce(&mut [Self::TargetPixel]),
                ) {
                    let line_begin = line * self.line.len();
                    let sub = &mut self.line[..range.len()];
                    render_fn(sub);
                    for (dst, src) in self.buffer[line_begin..][range].iter_mut().zip(sub) {
                        let p = Rgb8Pixel::from(*src);
                        *dst =
                            0xff000000 | ((p.r as u32) << 16) | ((p.g as u32) << 8) | (p.b as u32);
                    }
                }
            }
            self.renderer.render_by_line(FrameBuffer {
                buffer: &mut target_buffer,
                line: vec![Default::default(); width.get() as usize],
            })
        };

        let damage = region
            .iter()
            .filter_map(|(pos, size)| {
                Some(softbuffer::Rect {
                    x: pos.x as u32,
                    y: pos.y as u32,
                    width: NonZeroU32::new(size.width)?,
                    height: NonZeroU32::new(size.height)?,
                })
            })
            .collect::<Vec<_>>();
        if !damage.is_empty() {
            winit_window.pre_present_notify();
            target_buffer
                .present_with_damage(&damage)
                .map_err(|e| format!("Error presenting softbuffer buffer: {e}"))?;
        }
        Ok(DrawOutcome::Success)
    }

    fn as_core_renderer(&self) -> &dyn i_slint_core::renderer::Renderer {
        &self.renderer
    }

    fn occluded(&self, _: bool) {
        // On X11 and Windows, the buffer is completely cleared when the window is hidden
        // and the buffer age doesn't respect that, so clean the partial rendering cache.
        // MeatShell patch: remember it too. `render()` re-derives the repaint type
        // from the softbuffer buffer age, which reports a reusable buffer and would
        // repaint only the dirty rects. On Windows a minimised window comes back with
        // an empty surface, so the part that was hidden stayed unpainted (transparent)
        // until something else happened to redraw it.
        self.force_full_repaint.set(true);
        self.occluded_at.set(Some(std::time::Instant::now()));
        self.renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
    }

    fn resume(
        &self,
        active_event_loop: &ActiveEventLoop,
        window_attributes: winit::window::WindowAttributes,
        _window_adapter_weak: std::rc::Weak<crate::winitwindowadapter::WinitWindowAdapter>,
    ) -> Result<Arc<winit::window::Window>, PlatformError> {
        let winit_window =
            active_event_loop.create_window(window_attributes).map_err(|winit_os_error| {
                PlatformError::from(format!(
                    "Error creating native window for software rendering: {winit_os_error}"
                ))
            })?;
        let winit_window = Arc::new(winit_window);

        let context = softbuffer::Context::new(winit_window.clone())
            .map_err(|e| format!("Error creating softbuffer context: {e}"))?;

        let surface = softbuffer::Surface::new(&context, winit_window.clone()).map_err(
            |softbuffer_error| format!("Error creating softbuffer surface: {softbuffer_error}"),
        )?;

        *self._context.borrow_mut() = Some(context);
        *self.surface.borrow_mut() = Some(surface);

        Ok(winit_window)
    }

    fn suspend(&self) -> Result<(), PlatformError> {
        drop(self.surface.borrow_mut().take());
        drop(self._context.borrow_mut().take());
        Ok(())
    }
}
