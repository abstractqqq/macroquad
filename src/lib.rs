//!
//! `rayquad` is a simple and easy to use game library for Rust programming language.
//!
//! `rayquad` attempts to avoid any rust-specific programming concepts like lifetimes/borrowing, making it very friendly for rust beginners.
//!
//! ## Supported platforms
//!
//! * PC: Windows/Linux/MacOS
//! * Android
//! * IOS
//!
//! ## Features
//!
//! * Same code for all supported platforms, no platform dependent defines required
//! * Efficient 2D rendering with automatic geometry batching
//! * Minimal amount of dependencies: build after `cargo clean` takes only 16s on x230(~6years old laptop)
//! * Native desktop and mobile targets
//! # Example
//! ```no_run
//! use rayquad::prelude::*;
//!
//! fn main() {
//!     rayquad::Window::new("BasicShapes", game());
//! }
//!
//! async fn game() {
//!     loop {
//!         clear_background(RED);
//!
//!         draw_line(40.0, 40.0, 100.0, 200.0, 15.0, BLUE);
//!         draw_rectangle(screen_width() / 2.0 - 60.0, 100.0, 120.0, 60.0, GREEN);
//!         draw_circle(screen_width() - 30.0, screen_height() - 30.0, 15.0, YELLOW);
//!         draw_text("HELLO", 20.0, 20.0, 20.0, DARKGRAY);
//!
//!         next_frame().await
//!     }
//! }
//!```

extern crate alloc;

use miniquad::*;

use std::collections::VecDeque;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;

pub mod exec;
pub mod quad_gl;
#[allow(dead_code)]
pub mod slotmap;
mod tobytes;

pub mod audio;
pub mod camera;
pub mod color;
pub mod file;
pub mod input;
pub mod material;
pub mod math;
pub mod models;
pub mod shapes;
pub mod text;
pub mod texture;
pub mod time;
pub mod window;

pub mod experimental;

pub mod prelude;

mod error;

pub use color::color_u8;
pub use error::Error;

/// Starts a RayQuad application.
///
/// ```skip
/// fn main() {
///     Window::new("Window name", game());
/// }
/// async fn game() {}
/// ```
///
/// ```skip
/// fn window_conf() -> Conf {
///     Conf {
///         window_title: "Window name".to_owned(),
///         fullscreen: true,
///         ..Default::default()
///     }
/// }
/// fn main() {
///     Window::from_config(window_conf(), game());
/// }
/// async fn game() {}
/// ```
///
/// ## Error handling
///
/// The application future can return a result handled by user code before it
/// completes.
/// The most typical use cases are:
/// * `async fn main() {}`
/// * `async fn main() -> Result<(), Error> {}` (note that `Error` should implement `Debug`)
///
/// When a lot of third party crates are involved and very different errors may happens, `anyhow` crate may help:
/// * `async fn main() -> anyhow::Result<()> {}`
///
/// For better control over game errors custom error type may be introduced:
/// ```skip
/// #[derive(Debug)]
/// enum GameError {
///     FileError(rayquad::FileError),
///     SomeThirdPartyCrateError(somecrate::Error)
/// }
/// impl From<rayquad::file::FileError> for GameError {
///     fn from(error: rayquad::file::FileError) -> GameError {
///         GameError::FileError(error)
///     }
/// }
/// impl From<somecrate::Error> for GameError {
///     fn from(error: somecrate::Error) -> GameError {
///         GameError::SomeThirdPartyCrateError(error)
///     }
/// }
/// ```

/// Cross platform random generator.
pub mod rand;
pub use rand as quad_rand;

#[cfg(not(feature = "log-rs"))]
/// Logging macros, available with miniquad "log-impl" feature.
pub mod logging {
    pub use miniquad::{debug, error, info, trace, warn};
}
#[cfg(feature = "log-rs")]
// Use logging facade
pub use ::log as logging;
pub use miniquad;
#[cfg(feature = "font-rasterize")]
pub use swash;

use crate::{
    color::{colors::*, Color},
    quad_gl::QuadGl,
    texture::TextureHandle,
};

use glam::{vec2, Mat4, Vec2};

pub(crate) mod thread_assert {
    static mut THREAD_ID: Option<std::thread::ThreadId> = None;

    pub fn set_thread_id() {
        unsafe {
            THREAD_ID = Some(std::thread::current().id());
        }
    }

    #[inline]
    pub fn same_thread() {
        #[cfg(debug_assertions)]
        unsafe {
            thread_local! {
                static CURRENT_THREAD_ID: std::thread::ThreadId = std::thread::current().id();
            }
            assert!(THREAD_ID.is_some());
            assert!(THREAD_ID.unwrap() == CURRENT_THREAD_ID.with(|id| *id));
        }
    }
}
struct Context {
    audio_context: audio::AudioContext,

    blocking_event_loop: bool,

    simulate_mouse_with_touch: bool,

    keyboard: input::KeyboardState,
    mouse_buttons: input::MouseButtonState,
    touches: Vec<input::Touch>,
    chars_pressed_queue: VecDeque<char>,
    mouse_position: Vec2,
    /// raw `mouse_position` at the end of the previous frame
    last_mouse_position: Option<Vec2>,
    mouse_wheel: Vec2,

    prevent_quit_event: bool,
    quit_requested: bool,

    cursor_grabbed: bool,

    gl: QuadGl,
    camera_matrix: Option<Mat4>,

    coroutines_context: experimental::coroutines::CoroutinesContext,
    default_font: text::Font,
    text_renderer: text::renderer::TextRenderer,

    pc_assets_folder: Option<Box<str>>,

    start_time: f64,
    last_frame_time: f64,
    frame_time: f64,

    camera_stack: Vec<camera::CameraState>,
    unwind: bool,
    recovery_future: Option<Pin<Box<dyn Future<Output = ()>>>>,

    quad_context: miniquad::Context,

    default_filter_mode: crate::quad_gl::FilterMode,
    textures: crate::texture::TexturesContext,

    update_on: conf::UpdateTrigger,

    dropped_files: Vec<DroppedFile>,
}

impl Context {
    const DEFAULT_BG_COLOR: Color = BLACK;

    fn new(
        update_on: conf::UpdateTrigger,
        default_filter_mode: crate::FilterMode,
        draw_call_vertex_capacity: usize,
        draw_call_index_capacity: usize,
    ) -> Context {
        let mut ctx = miniquad::window::new_rendering_backend();
        let blocking_event_loop = miniquad::window::blocking_event_loop();
        let now = miniquad::date::now();

        let text_renderer = text::renderer::TextRenderer::new();
        let default_font = text::load_default_font(&mut ctx, default_filter_mode);

        Context {
            blocking_event_loop,

            simulate_mouse_with_touch: true,

            keyboard: input::KeyboardState::new(),
            chars_pressed_queue: VecDeque::new(),
            mouse_buttons: input::MouseButtonState::default(),
            touches: Vec::new(),
            mouse_position: vec2(0., 0.),
            last_mouse_position: None,
            mouse_wheel: vec2(0., 0.),

            prevent_quit_event: false,
            quit_requested: false,

            cursor_grabbed: false,

            camera_matrix: None,
            gl: QuadGl::new(
                &mut ctx,
                draw_call_vertex_capacity,
                draw_call_index_capacity,
            ),

            default_font,
            text_renderer,
            camera_stack: vec![],

            audio_context: audio::AudioContext::new(),
            coroutines_context: experimental::coroutines::CoroutinesContext::new(),

            pc_assets_folder: None,

            start_time: now,
            last_frame_time: now,
            frame_time: 1. / 60.,

            unwind: false,
            recovery_future: None,

            quad_context: ctx,

            default_filter_mode,
            textures: crate::texture::TexturesContext::new(),
            update_on,

            dropped_files: Vec::new(),
        }
    }

    /// Returns the handle for this texture.
    pub fn raw_miniquad_id(&self, handle: &TextureHandle) -> miniquad::TextureId {
        self.textures.resolve(handle, self.gl.white_texture)
    }

    /// Returns the files which have been dropped onto the window.
    pub fn dropped_files(&mut self) -> Vec<DroppedFile> {
        std::mem::take(&mut self.dropped_files)
    }

    fn begin_frame(&mut self) {
        let color = Self::DEFAULT_BG_COLOR;

        self.quad_context
            .clear(Some((color.r, color.g, color.b, color.a)), None, None);
        self.gl.reset();
        // a camera left active by the previous frame must not leak into this one
        self.camera_matrix = None;
        self.camera_stack.clear();
    }

    fn end_frame(&mut self) {
        self.perform_render_passes();

        self.quad_context.commit_frame();

        self.mouse_wheel = Vec2::new(0., 0.);
        self.keyboard.clear_frame();
        self.mouse_buttons.clear_frame();
        self.last_mouse_position = Some(self.mouse_position);

        self.quit_requested = false;

        self.textures.garbage_collect(&mut self.quad_context);

        // remove all touches that were Ended or Cancelled
        // and change all Started or Moved touches to Stationary
        self.touches.retain_mut(|touch| match touch.phase {
            input::TouchPhase::Ended | input::TouchPhase::Cancelled => false,
            input::TouchPhase::Started | input::TouchPhase::Moved => {
                touch.phase = input::TouchPhase::Stationary;
                true
            }
            input::TouchPhase::Stationary => true,
        });

        self.dropped_files.clear();
    }

    pub(crate) fn pixel_perfect_projection_matrix(&self) -> glam::Mat4 {
        let (width, height) = logical_screen_size();
        glam::camera::rh::proj::opengl::orthographic(
            0.,
            width,
            height,
            0.,
            -1.,
            1.,
        )
    }

    pub(crate) fn projection_matrix(&self) -> glam::Mat4 {
        if let Some(matrix) = self.camera_matrix {
            matrix
        } else {
            self.pixel_perfect_projection_matrix()
        }
    }

    pub(crate) fn perform_render_passes(&mut self) {
        let matrix = self.projection_matrix();
        let screen_size = miniquad::window::screen_size();
        let time = (miniquad::date::now() - self.start_time) as f32;

        self.gl
            .submit(&mut self.quad_context, matrix, screen_size, time);
    }

    /// Sets the texture for the following `gl` geometry, resolving the handle
    /// without going through the global context.
    pub(crate) fn set_gl_texture(&mut self, texture: Option<&texture::Texture2D>) {
        let texture = texture.map(|t| self.raw_miniquad_id(&t.texture));
        self.gl.texture_id(texture);
    }
}

/// Window size in logical pixels (framebuffer pixels / DPI scale), read live from miniquad.
///
/// Not cached: miniquad updates its size as soon as the OS resizes the window, while
/// `resize_event` arrives later. A cached copy disagreed with the real framebuffer for a frame
/// after startup or a resize, so layout and projection used different sizes.
pub(crate) fn logical_screen_size() -> (f32, f32) {
    let (width, height) = miniquad::window::screen_size();
    let dpi = miniquad::window::dpi_scale();
    (width / dpi, height / dpi)
}

#[no_mangle]
static mut CONTEXT: Option<Context> = None;

fn get_context() -> &'static mut Context {
    thread_assert::same_thread();

    unsafe { CONTEXT.as_mut().unwrap_or_else(|| panic!()) }
}

fn get_quad_context() -> &'static mut miniquad::Context {
    thread_assert::same_thread();

    unsafe {
        assert!(CONTEXT.is_some());
    }

    unsafe { &mut CONTEXT.as_mut().unwrap().quad_context }
}

struct Stage {
    main_future: Pin<Box<dyn Future<Output = ()>>>,
    /// The first frame only presents a cleared screen; user code starts on the second.
    first_frame_done: bool,
}

impl EventHandler for Stage {
    fn resize_event(&mut self, width: f32, height: f32) {
        // The size is not cached: miniquad already has the new size before this event arrives,
        // and every reader asks miniquad directly (see `logical_screen_size`).
        let _ = (width, height);
        if get_context().blocking_event_loop {
            miniquad::window::schedule_update();
        }
    }

    fn raw_mouse_motion(&mut self, x: f32, y: f32) {
        let context = get_context();

        if context.cursor_grabbed {
            context.mouse_position += Vec2::new(x, y);
        }
    }

    fn mouse_motion_event(&mut self, x: f32, y: f32) {
        let context = get_context();

        if !context.cursor_grabbed {
            context.mouse_position = Vec2::new(x, y);
        }

        if context.update_on.mouse_motion {
            miniquad::window::schedule_update();
        }
    }

    fn mouse_wheel_event(&mut self, x: f32, y: f32) {
        let context = get_context();

        context.mouse_wheel.x = x;
        context.mouse_wheel.y = y;

        if context.update_on.mouse_wheel {
            miniquad::window::schedule_update();
        }
    }

    fn mouse_button_down_event(&mut self, btn: MouseButton, x: f32, y: f32) {
        let context = get_context();

        context.mouse_buttons.press(btn);

        if !context.cursor_grabbed {
            context.mouse_position = Vec2::new(x, y);
        }

        if context.update_on.mouse_down {
            miniquad::window::schedule_update();
        }
    }

    fn mouse_button_up_event(&mut self, btn: MouseButton, x: f32, y: f32) {
        let context = get_context();
        //     println!("btn = {}", btn as u32);
        context.mouse_buttons.release(btn);

        if !context.cursor_grabbed {
            context.mouse_position = Vec2::new(x, y);
        }
        if context.update_on.mouse_up {
            miniquad::window::schedule_update();
        }
    }

    fn mouse_leave_event(&mut self) {
        let context = get_context();
        context.mouse_buttons.release_all();
    }

    fn mouse_enter_event(&mut self, btn: MouseButton, x: f32, y: f32) {
        let context = get_context();

        if !context.cursor_grabbed {
            context.mouse_position = Vec2::new(x, y);
        }

        if btn != MouseButton::Unknown {
            context.mouse_buttons.press(btn);
        }

        if context.update_on.mouse_up {
            miniquad::window::schedule_update();
        }
    }

    fn touch_event(&mut self, phase: TouchPhase, id: u64, x: f32, y: f32) {
        let context = get_context();

        let touch = input::Touch {
            id,
            phase: phase.into(),
            position: Vec2::new(x, y),
        };
        match context.touches.iter_mut().find(|t| t.id == id) {
            Some(existing) => *existing = touch,
            None => context.touches.push(touch),
        }

        if context.simulate_mouse_with_touch {
            if phase == TouchPhase::Started {
                self.mouse_button_down_event(MouseButton::Left, x, y);
            }

            if phase == TouchPhase::Ended {
                self.mouse_button_up_event(MouseButton::Left, x, y);
            }

            if phase == TouchPhase::Moved {
                self.mouse_motion_event(x, y);
            }
        } else if context.update_on.touch {
            miniquad::window::schedule_update();
        };

        if context.update_on.mouse_down {
            miniquad::window::schedule_update();
        }
    }

    fn char_event(&mut self, character: char, _modifiers: KeyMods, _repeat: bool) {
        let context = get_context();

        context.chars_pressed_queue.push_back(character);
    }

    fn key_down_event(&mut self, keycode: KeyCode, _modifiers: KeyMods, repeat: bool) {
        let context = get_context();
        context.keyboard.press(keycode, repeat);

        if context
            .update_on
            .specific_key
            .as_ref()
            .map_or(context.update_on.key_down, |keys| keys.contains(&keycode))
        {
            miniquad::window::schedule_update();
        }
    }

    fn key_up_event(&mut self, keycode: KeyCode, _modifiers: KeyMods) {
        let context = get_context();
        context.keyboard.release(keycode);
    }

    fn update(&mut self) {
        // TODO: consider making it a part of miniquad?
        std::thread::yield_now();
    }

    fn files_dropped_event(&mut self) {
        let context = get_context();
        let (paths, bytes) = miniquad::window::take_dropped_files();
        let len = paths.len().max(bytes.len());
        let mut paths = paths.into_iter();
        let mut bytes = bytes.into_iter();
        context.dropped_files.reserve(len);
        for _ in 0..len {
            context.dropped_files.push(DroppedFile {
                path: paths.next(),
                bytes: bytes.next(),
            });
        }
    }

    fn draw(&mut self) {
        use std::panic;

        get_context().begin_frame();

        // Window managers may resize a new window right after it is shown (COSMIC shrinks any
        // floating window larger than 2/3 of the work area), and the resize event arrives after
        // the first frame. Drawn at the requested size, that frame would be misplaced in the
        // smaller window. So the first frame only presents the cleared screen, and user code
        // starts once the resize has been handled.
        if !self.first_frame_done {
            self.first_frame_done = true;
            let context = get_context();
            context.end_frame();
            context.last_frame_time = date::now();
            return;
        }

        fn maybe_unwind(unwind: bool, f: impl FnOnce() + Sized + panic::UnwindSafe) -> bool {
            if unwind {
                panic::catch_unwind(f).is_ok()
            } else {
                f();
                true
            }
        }

        let result = maybe_unwind(
            get_context().unwind,
            AssertUnwindSafe(|| {
                if exec::resume(&mut self.main_future).is_some() {
                    self.main_future = Box::pin(async move {});
                    miniquad::window::quit();
                    return;
                }
                get_context().coroutines_context.update();
            }),
        );

        if result == false {
            if let Some(recovery_future) = get_context().recovery_future.take() {
                self.main_future = recovery_future;
            }
        }

        let context = get_context();
        context.end_frame();
        let now = date::now();
        context.frame_time = now - context.last_frame_time;
        context.last_frame_time = now;
    }

    fn window_restored_event(&mut self) {
        let context = get_context();

        if context.cursor_grabbed {
            miniquad::window::set_cursor_grab(true);
        }

        #[cfg(target_os = "android")]
        context.audio_context.resume();
        #[cfg(target_os = "android")]
        if context.blocking_event_loop {
            miniquad::window::schedule_update();
        }
    }

    fn window_minimized_event(&mut self) {
        let context = get_context();

        #[cfg(target_os = "android")]
        context.audio_context.pause();

        // Clear held down keys and button and announce them as released
        context.mouse_buttons.release_all();
        context.keyboard.release_all();

        // Announce all touches as released
        for touch in context.touches.iter_mut() {
            touch.phase = input::TouchPhase::Ended;
        }
    }

    fn quit_requested_event(&mut self) {
        let context = get_context();
        if context.prevent_quit_event {
            miniquad::window::cancel_quit();
            context.quit_requested = true;
        }
    }
}

pub mod conf {
    #[derive(Default, Debug)]
    pub struct UpdateTrigger {
        pub key_down: bool,
        pub mouse_down: bool,
        pub mouse_up: bool,
        pub mouse_motion: bool,
        pub mouse_wheel: bool,
        pub specific_key: Option<Vec<crate::KeyCode>>,
        pub touch: bool,
    }

    #[derive(Debug)]
    pub struct Conf {
        pub miniquad_conf: miniquad::conf::Conf,
        /// With miniquad_conf.platform.blocking_event_loop = true,
        /// next_frame().await will never finish and will wait forever with
        /// zero CPU usage.
        /// update_on will tell rayquad when to proceed with the event loop.
        pub update_on: Option<UpdateTrigger>,
        pub default_filter_mode: crate::FilterMode,
        /// Macroquad performs automatic and static batching for each
        /// draw_* call. For each draw call, it pre-allocate a huge cpu/gpu
        /// buffer to add vertices to. When it exceeds the buffer, it allocates the
        /// new one, marking the new draw call.
        ///
        /// Some examples when altering those values migh be convinient:
        /// - for huge 3d models that do not fit into a single draw call, increasing
        ///     the buffer size might be easier than splitting the model.
        /// - when each draw_* call got its own material,
        ///     buffer size might be reduced to save some memory
        pub draw_call_vertex_capacity: usize,
        pub draw_call_index_capacity: usize,
    }

    impl Default for Conf {
        fn default() -> Self {
            Self {
                miniquad_conf: miniquad::conf::Conf::default(),
                update_on: Some(UpdateTrigger::default()),
                default_filter_mode: crate::FilterMode::Linear,
                draw_call_vertex_capacity: 10000,
                draw_call_index_capacity: 5000,
            }
        }
    }
}

impl From<miniquad::conf::Conf> for conf::Conf {
    fn from(conf: miniquad::conf::Conf) -> conf::Conf {
        conf::Conf {
            miniquad_conf: conf,
            update_on: None,
            default_filter_mode: crate::FilterMode::Linear,
            draw_call_vertex_capacity: 10000,
            draw_call_index_capacity: 5000,
        }
    }
}

/// Not meant to be used directly, only from the macro.
#[doc(hidden)]
pub struct Window {}

impl Window {
    pub fn new(label: &str, future: impl Future<Output = ()> + 'static) {
        Window::from_config(
            conf::Conf {
                miniquad_conf: miniquad::conf::Conf {
                    window_title: label.to_string(),
                    ..Default::default()
                },
                ..Default::default()
            },
            future,
        );
    }

    pub fn from_config(config: impl Into<conf::Conf>, future: impl Future<Output = ()> + 'static) {
        let conf::Conf {
            miniquad_conf,
            update_on,
            default_filter_mode,
            draw_call_vertex_capacity,
            draw_call_index_capacity,
        } = config.into();
        miniquad::start(miniquad_conf, move || {
            thread_assert::set_thread_id();
            let context = Context::new(
                update_on.unwrap_or_default(),
                default_filter_mode,
                draw_call_vertex_capacity,
                draw_call_index_capacity,
            );
            unsafe { CONTEXT = Some(context) };

            Stage {
                main_future: Box::pin(async {
                    future.await;
                    unsafe {
                        if let Some(ctx) = CONTEXT.as_mut() {
                            ctx.gl.reset();
                        }
                    }
                }),
                first_frame_done: false,
            }
        });
    }
}

/// Information about a dropped file.
pub struct DroppedFile {
    pub path: Option<std::path::PathBuf>,
    pub bytes: Option<Vec<u8>>,
}
