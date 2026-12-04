//! Loading and rendering textures. Also render textures, per-pixel image manipulations.

use crate::{color::Color, file::load_file, get_context, get_quad_context, math::Rect, Error};
use miniquad::RenderingBackend;

pub use crate::quad_gl::FilterMode;
use crate::quad_gl::{DrawMode, Vertex};
use crate::slotmap::{DefaultKey as TextureSlotId, SlotMap};
use glam::{vec2, Vec2};
use std::{io::Cursor, sync::Arc};

mod png_rgb;
mod qoi;

pub(crate) use qoi::decode_qoi_rgba8;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Largest PNG accepted, in pixels: 64 MP, i.e. 256 MiB of RGBA8 (for example 8192x8192).
///
/// The header alone sets the output size, so without a cap a tiny file could claim
/// 65535x65535 and make the decoder allocate about 16 GiB before reading any pixel data.
pub const MAX_PNG_PIXELS: usize = 64 * 1024 * 1024;

pub(crate) fn decode_png_rgba8(bytes: &[u8]) -> Result<(u16, u16, Vec<u8>), Error> {
    if let Some(decoded) = png_rgb::decode(bytes)? {
        return Ok(decoded);
    }
    decode_png_rgba8_general(bytes)
}

/// Benchmark hooks: the fast path alone (`None` if it does not apply) and the general decoder.
#[doc(hidden)]
pub fn bench_decode_png_fast(bytes: &[u8]) -> Option<(u16, u16, Vec<u8>)> {
    png_rgb::decode(bytes).unwrap()
}
#[doc(hidden)]
pub fn bench_decode_png_general(bytes: &[u8]) -> (u16, u16, Vec<u8>) {
    decode_png_rgba8_general(bytes).unwrap()
}

/// General PNG decoder (`png` crate) for everything the fast path does not handle.
fn decode_png_rgba8_general(bytes: &[u8]) -> Result<(u16, u16, Vec<u8>), Error> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    // CRC32/Adler-32 verification only catches corrupted files; skip it in release builds.
    #[cfg(not(debug_assertions))]
    decoder.ignore_checksums(true);
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);

    let mut reader = decoder.read_info()?;

    // Validate dimensions before allocating the output buffer.
    let (width, height) = reader.info().size();
    let width = u16::try_from(width)
        .map_err(|_| Error::UnknownError("PNG image width exceeds 65535 pixels"))?;
    let height = u16::try_from(height)
        .map_err(|_| Error::UnknownError("PNG image height exceeds 65535 pixels"))?;

    let pixel_count = width as usize * height as usize;
    if pixel_count > MAX_PNG_PIXELS {
        return Err(Error::UnknownError(
            "PNG image exceeds MAX_PNG_PIXELS (64 megapixels)",
        ));
    }
    let output_size = reader
        .output_buffer_size()
        .ok_or(Error::UnknownError("PNG image is too large to decode"))?;
    // GrayscaleAlpha is expanded to RGBA in place, so reserve room for that up front.
    let mut decoded = Vec::with_capacity(output_size.max(pixel_count * 4));
    decoded.resize(output_size, 0);
    let info = reader.next_frame(&mut decoded)?;
    decoded.truncate(info.buffer_size());

    let rgba = match (info.color_type, info.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => decoded,
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => {
            // Expand GA -> GGGA back to front: pixel i reads bytes 2i..2i+2 and writes
            // 4i..4i+4, so a write never clobbers a source byte that is still unread.
            decoded.resize(pixel_count * 4, 0);
            for i in (0..pixel_count).rev() {
                let (g, a) = (decoded[2 * i], decoded[2 * i + 1]);
                decoded[4 * i..4 * i + 4].copy_from_slice(&[g, g, g, a]);
            }
            decoded
        }
        _ => {
            return Err(Error::UnknownError(
                "PNG decoder produced an unsupported pixel format",
            ));
        }
    };

    Ok((width, height, rgba))
}

/// Decodes PNG or QOI bytes (detected by their magic bytes) into `(width, height, rgba8)`.
pub(crate) fn decode_image_rgba8(bytes: &[u8]) -> Result<(u16, u16, Vec<u8>), Error> {
    if bytes.starts_with(PNG_MAGIC) {
        decode_png_rgba8(bytes)
    } else if bytes.starts_with(qoi::QOI_MAGIC) {
        decode_qoi_rgba8(bytes)
    } else {
        Err(Error::UnknownError(
            "unrecognized image format (expected PNG or QOI)",
        ))
    }
}

fn with_path<T>(path: &str, result: Result<T, Error>) -> Result<T, Error> {
    result.map_err(|error| Error::ImageDecodeError {
        path: path.to_string(),
        error: Box::new(error),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextureSlotGuarded(pub TextureSlotId);

#[derive(Debug, Clone, PartialEq)]
pub enum TextureHandle {
    // texture that belongs to rayquad and follows normal garbage collection rules
    Managed(Arc<TextureSlotGuarded>),
    ManagedWeak(TextureSlotId),
    // raw miniquad texture, there are no guarantees that this texture is not yet deleted
    Unmanaged(miniquad::TextureId),
}

pub(crate) struct TexturesContext {
    textures: SlotMap<TextureSlotId, miniquad::TextureId>,
    removed: Vec<TextureSlotId>,
    removed_render_passes: Vec<miniquad::RenderPass>,
}
impl TexturesContext {
    pub fn new() -> TexturesContext {
        TexturesContext {
            textures: SlotMap::with_key(),
            removed: Vec::new(),
            removed_render_passes: Vec::new(),
        }
    }
    fn schedule_removed(&mut self, texture: TextureSlotId) {
        self.removed.push(texture);
    }
    fn schedule_render_pass_removed(&mut self, pass: miniquad::RenderPass) {
        self.removed_render_passes.push(pass);
    }
    fn store_texture(&mut self, texture: miniquad::TextureId) -> TextureHandle {
        TextureHandle::Managed(Arc::new(TextureSlotGuarded(self.textures.insert(texture))))
    }
    pub fn texture(&self, texture: TextureSlotId) -> Option<miniquad::TextureId> {
        self.textures.get(texture).copied()
    }
    /// Resolves a handle to its miniquad id, `fallback` for freed textures.
    pub(crate) fn resolve(
        &self,
        handle: &TextureHandle,
        fallback: miniquad::TextureId,
    ) -> miniquad::TextureId {
        match handle {
            TextureHandle::Unmanaged(texture) => *texture,
            TextureHandle::Managed(texture) => self.texture(texture.0).unwrap_or(fallback),
            TextureHandle::ManagedWeak(texture) => self.texture(*texture).unwrap_or(fallback),
        }
    }
    // fn remove(&mut self, texture: TextureSlotId) {
    //     self.textures.remove(texture);
    // }
    pub fn garbage_collect(&mut self, ctx: &mut miniquad::Context) {
        // Delete RenderPasses first, then textures (safer for attachments/FBOs)
        for pass in self.removed_render_passes.drain(0..) {
            ctx.delete_render_pass(pass);
        }

        for texture in self.removed.drain(0..) {
            if let Some(texture) = self.textures.get(texture).copied() {
                ctx.delete_texture(texture);
            }
            self.textures.remove(texture);
        }
    }
}

/// Image, data stored in CPU memory
#[derive(Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub width: u16,
    pub height: u16,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes.len()", &self.bytes.len())
            .finish()
    }
}

impl Image {
    /// Creates an empty Image.
    ///
    /// ```
    /// # use rayquad::prelude::*;
    /// let image = Image::empty();
    /// ```
    pub const fn empty() -> Image {
        Image {
            width: 0,
            height: 0,
            bytes: vec![],
        }
    }

    /// Creates an Image from PNG encoded bytes.
    pub fn from_png_bytes(bytes: &[u8]) -> Result<Image, Error> {
        let (width, height, bytes) = decode_png_rgba8(bytes)?;

        Ok(Image {
            width,
            height,
            bytes,
        })
    }

    /// Creates an Image from QOI encoded bytes.
    pub fn from_qoi_bytes(bytes: &[u8]) -> Result<Image, Error> {
        let (width, height, bytes) = decode_qoi_rgba8(bytes)?;

        Ok(Image {
            width,
            height,
            bytes,
        })
    }

    /// Creates an Image from PNG or QOI encoded bytes, detecting the format from its header.
    pub fn from_file_bytes(bytes: &[u8]) -> Result<Image, Error> {
        let (width, height, bytes) = decode_image_rgba8(bytes)?;

        Ok(Image {
            width,
            height,
            bytes,
        })
    }

    /// Creates an Image filled with the provided [Color].
    pub fn gen_image_color(width: u16, height: u16, color: Color) -> Image {
        let mut bytes = vec![0; width as usize * height as usize * 4];
        for i in 0..width as usize * height as usize {
            bytes[i * 4 + 0] = (color.r * 255.) as u8;
            bytes[i * 4 + 1] = (color.g * 255.) as u8;
            bytes[i * 4 + 2] = (color.b * 255.) as u8;
            bytes[i * 4 + 3] = (color.a * 255.) as u8;
        }
        Image {
            width,
            height,
            bytes,
        }
    }

    /// Updates this image from a slice of [Color]s.
    pub fn update(&mut self, colors: &[Color]) {
        assert!(self.width as usize * self.height as usize == colors.len());

        for i in 0..colors.len() {
            self.bytes[i * 4] = (colors[i].r * 255.) as u8;
            self.bytes[i * 4 + 1] = (colors[i].g * 255.) as u8;
            self.bytes[i * 4 + 2] = (colors[i].b * 255.) as u8;
            self.bytes[i * 4 + 3] = (colors[i].a * 255.) as u8;
        }
    }

    /// Returns the width of this image.
    pub const fn width(&self) -> usize {
        self.width as usize
    }

    /// Returns the height of this image.
    pub const fn height(&self) -> usize {
        self.height as usize
    }

    /// Returns this image's data as a slice of 4-byte arrays.
    pub fn get_image_data(&self) -> &[[u8; 4]] {
        use std::slice;
        assert!(self.width as usize * self.height as usize * 4 == self.bytes.len());

        unsafe {
            slice::from_raw_parts(
                self.bytes.as_ptr() as *const [u8; 4],
                self.width as usize * self.height as usize,
            )
        }
    }

    /// Returns this image's data as a mutable slice of 4-byte arrays.
    pub fn get_image_data_mut(&mut self) -> &mut [[u8; 4]] {
        use std::slice;
        assert!(self.width as usize * self.height as usize * 4 == self.bytes.len());

        unsafe {
            slice::from_raw_parts_mut(
                self.bytes.as_mut_ptr() as *mut [u8; 4],
                self.width as usize * self.height as usize,
            )
        }
    }

    /// Modifies a pixel [Color] in this image.
    pub fn set_pixel(&mut self, x: u32, y: u32, color: Color) {
        assert!(x < self.width as u32);
        assert!(y < self.height as u32);

        let width = self.width;

        self.get_image_data_mut()[(y * width as u32 + x) as usize] = color.into();
    }

    /// Returns a pixel [Color] from this image.
    pub fn get_pixel(&self, x: u32, y: u32) -> Color {
        self.get_image_data()[(y * self.width as u32 + x) as usize].into()
    }

    /// Returns an Image from a rect inside this image.
    pub fn sub_image(&self, rect: Rect) -> Image {
        let width = rect.w as usize;
        let height = rect.h as usize;
        let mut bytes = vec![0; width * height * 4];

        let x = rect.x as usize;
        let y = rect.y as usize;
        let mut n = 0;
        for y in y..y + height {
            for x in x..x + width {
                bytes[n] = self.bytes[y * self.width as usize * 4 + x * 4 + 0];
                bytes[n + 1] = self.bytes[y * self.width as usize * 4 + x * 4 + 1];
                bytes[n + 2] = self.bytes[y * self.width as usize * 4 + x * 4 + 2];
                bytes[n + 3] = self.bytes[y * self.width as usize * 4 + x * 4 + 3];
                n += 4;
            }
        }
        Image {
            width: width as u16,
            height: height as u16,
            bytes,
        }
    }

    /// Blends this image with another image (of identical dimensions)
    /// Inspired by  OpenCV saturated blending
    pub fn blend(&mut self, other: &Image) {
        assert!(
            self.width as usize * self.height as usize
                == other.width as usize * other.height as usize
        );

        for i in 0..self.bytes.len() / 4 {
            let c1: Color = Color {
                r: self.bytes[i * 4] as f32 / 255.,
                g: self.bytes[i * 4 + 1] as f32 / 255.,
                b: self.bytes[i * 4 + 2] as f32 / 255.,
                a: self.bytes[i * 4 + 3] as f32 / 255.,
            };
            let c2: Color = Color {
                r: other.bytes[i * 4] as f32 / 255.,
                g: other.bytes[i * 4 + 1] as f32 / 255.,
                b: other.bytes[i * 4 + 2] as f32 / 255.,
                a: other.bytes[i * 4 + 3] as f32 / 255.,
            };
            let new_color: Color = Color {
                r: f32::min(c1.r * c1.a + c2.r * c2.a, 1.),
                g: f32::min(c1.g * c1.a + c2.g * c2.a, 1.),
                b: f32::min(c1.b * c1.a + c2.b * c2.a, 1.),
                a: f32::max(c1.a, c2.a) + (1. - f32::max(c1.a, c2.a)) * f32::min(c1.a, c2.a),
            };
            self.bytes[i * 4] = (new_color.r * 255.) as u8;
            self.bytes[i * 4 + 1] = (new_color.g * 255.) as u8;
            self.bytes[i * 4 + 2] = (new_color.b * 255.) as u8;
            self.bytes[i * 4 + 3] = (new_color.a * 255.) as u8;
        }
    }

    /// Overlays an image on top of this one.
    /// Slightly different from blending two images,
    /// overlaying a completely transparent image has no effect
    /// on the original image, though blending them would.
    pub fn overlay(&mut self, other: &Image) {
        assert!(
            self.width as usize * self.height as usize
                == other.width as usize * other.height as usize
        );

        for i in 0..self.bytes.len() / 4 {
            let c1: Color = Color {
                r: self.bytes[i * 4] as f32 / 255.,
                g: self.bytes[i * 4 + 1] as f32 / 255.,
                b: self.bytes[i * 4 + 2] as f32 / 255.,
                a: self.bytes[i * 4 + 3] as f32 / 255.,
            };
            let c2: Color = Color {
                r: other.bytes[i * 4] as f32 / 255.,
                g: other.bytes[i * 4 + 1] as f32 / 255.,
                b: other.bytes[i * 4 + 2] as f32 / 255.,
                a: other.bytes[i * 4 + 3] as f32 / 255.,
            };
            let new_color: Color = Color {
                r: f32::min(c1.r * (1. - c2.a) + c2.r * c2.a, 1.),
                g: f32::min(c1.g * (1. - c2.a) + c2.g * c2.a, 1.),
                b: f32::min(c1.b * (1. - c2.a) + c2.b * c2.a, 1.),
                a: f32::min(c1.a + c2.a, 1.),
            };

            self.bytes[i * 4] = (new_color.r * 255.) as u8;
            self.bytes[i * 4 + 1] = (new_color.g * 255.) as u8;
            self.bytes[i * 4 + 2] = (new_color.b * 255.) as u8;
            self.bytes[i * 4 + 3] = (new_color.a * 255.) as u8;
        }
    }

    /// Saves this image as a PNG file.
    /// This method requires a backend that supports reading texture pixels.
    pub fn export_png(&self, path: &str) {
        let mut bytes = vec![0; self.width as usize * self.height as usize * 4];

        // flip the image before saving
        for y in 0..self.height as usize {
            for x in 0..self.width as usize * 4 {
                bytes[y * self.width as usize * 4 + x] =
                    self.bytes[(self.height as usize - y - 1) * self.width as usize * 4 + x];
            }
        }

        let file = std::fs::File::create(path).unwrap();
        let mut encoder = png::Encoder::new(file, self.width.into(), self.height.into());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&bytes).unwrap();
    }
}

/// Loads an [Image] from a PNG or QOI file into CPU memory.
pub async fn load_image(path: &str) -> Result<Image, Error> {
    let bytes = load_file(path).await?;

    with_path(path, Image::from_file_bytes(&bytes))
}

/// Loads a [Texture2D] from a PNG or QOI file into GPU memory.
pub async fn load_texture(path: &str) -> Result<Texture2D, Error> {
    let bytes = load_file(path).await?;

    with_path(path, Texture2D::from_file_bytes(&bytes))
}

#[derive(Debug, Clone)]
pub struct RenderPass {
    pub color_texture: Texture2D,
    pub depth_texture: Option<Texture2D>,
    pub render_pass: Arc<miniquad::RenderPass>,
}

#[derive(Debug, Clone)]
pub struct RenderTargetParams {
    /// 1 means no multi sampling.
    /// Note that sample_count > 1 is not supported on GL2, GLES2 and WebGL1
    pub sample_count: i32,

    /// depth: true creates a depth render target attachment and allows
    /// such a render target being used for a depth-testing cameras
    pub depth: bool,
}
impl Default for RenderTargetParams {
    fn default() -> RenderTargetParams {
        RenderTargetParams {
            sample_count: 1,
            depth: false,
        }
    }
}

impl RenderPass {
    /// Returns the miniquad handle for this render pass.
    pub fn raw_miniquad_id(&self) -> miniquad::RenderPass {
        *self.render_pass
    }
}

impl Drop for RenderPass {
    fn drop(&mut self) {
        // Safety: if strong_count < 2, this is the last strong ref.
        // No new strong references can be created after this point.
        if Arc::strong_count(&self.render_pass) < 2 {
            let ctx = get_context();
            ctx.textures.schedule_render_pass_removed(*self.render_pass);
        }
    }
}

#[derive(Clone, Debug)]
pub struct RenderTarget {
    pub texture: Texture2D,
    pub render_pass: RenderPass,
}

/// A shortcut to create a render target with sample_count: 1 and no depth buffer
pub fn render_target(width: u32, height: u32) -> RenderTarget {
    render_target_ex(width, height, RenderTargetParams::default())
}

/// A shortcut to create a render target with no depth buffer and `sample_count: 4`
pub fn render_target_msaa(width: u32, height: u32) -> RenderTarget {
    render_target_ex(
        width,
        height,
        RenderTargetParams {
            sample_count: 4,
            ..Default::default()
        },
    )
}

pub fn render_target_ex(width: u32, height: u32, params: RenderTargetParams) -> RenderTarget {
    let context = get_context();

    let color_texture = get_quad_context().new_render_texture(miniquad::TextureParams {
        width,
        height,
        sample_count: params.sample_count,
        ..Default::default()
    });
    let depth_texture = if params.depth {
        Some(
            get_quad_context().new_render_texture(miniquad::TextureParams {
                width,
                height,
                format: miniquad::TextureFormat::Depth,
                sample_count: params.sample_count,
                ..Default::default()
            }),
        )
    } else {
        None
    };
    let render_pass;
    let texture;
    if params.sample_count > 1 {
        let color_resolve_texture =
            get_quad_context().new_render_texture(miniquad::TextureParams {
                width,
                height,
                ..Default::default()
            });
        render_pass = get_quad_context().new_render_pass_mrt(
            &[color_texture],
            Some(&[color_resolve_texture]),
            depth_texture,
        );
        texture = color_resolve_texture;
    } else {
        render_pass = get_quad_context().new_render_pass_mrt(&[color_texture], None, depth_texture);
        texture = color_texture;
    }

    let texture = Texture2D {
        texture: context.textures.store_texture(texture),
    };

    let render_pass = RenderPass {
        color_texture: texture.clone(),
        depth_texture: None,
        render_pass: Arc::new(render_pass),
    };
    RenderTarget {
        texture,
        render_pass,
    }
}

#[derive(Debug, Clone)]
pub struct DrawTextureParams {
    pub dest_size: Option<Vec2>,

    /// Part of texture to draw. If None - draw the whole texture.
    /// Good use example: drawing an image from texture atlas.
    /// Is None by default
    pub source: Option<Rect>,

    /// Rotation in radians
    pub rotation: f32,

    /// Mirror on the X axis
    pub flip_x: bool,

    /// Mirror on the Y axis
    pub flip_y: bool,

    /// Rotate around this point.
    /// When `None`, rotate around the texture's center.
    /// When `Some`, the coordinates are in screen-space.
    /// E.g. pivot (0,0) rotates around the top left corner of the screen, not of the
    /// texture.
    pub pivot: Option<Vec2>,
}

impl Default for DrawTextureParams {
    fn default() -> DrawTextureParams {
        DrawTextureParams {
            dest_size: None,
            source: None,
            rotation: 0.,
            pivot: None,
            flip_x: false,
            flip_y: false,
        }
    }
}

pub fn draw_texture(texture: &Texture2D, x: f32, y: f32, color: Color) {
    draw_texture_ex(texture, x, y, color, Default::default());
}

pub fn draw_texture_ex(
    texture: &Texture2D,
    x: f32,
    y: f32,
    color: Color,
    params: DrawTextureParams,
) {
    let context = get_context();

    let [width, height] = texture.size().to_array();

    let Rect {
        x: mut sx,
        y: mut sy,
        w: mut sw,
        h: mut sh,
    } = params.source.unwrap_or(Rect {
        x: 0.,
        y: 0.,
        w: width,
        h: height,
    });

    let (mut w, mut h) = match params.dest_size {
        Some(dst) => (dst.x, dst.y),
        _ => (sw, sh),
    };
    let mut x = x;
    let mut y = y;
    if params.flip_x {
        x += w;
        w = -w;
    }
    if params.flip_y {
        y += h;
        h = -h;
    }

    let p = if params.rotation == 0.0 {
        [
            vec2(x, y),
            vec2(x + w, y),
            vec2(x + w, y + h),
            vec2(x, y + h),
        ]
    } else {
        let pivot = params.pivot.unwrap_or(vec2(x + w / 2., y + h / 2.));
        let m = pivot;
        let p = [
            vec2(x, y) - pivot,
            vec2(x + w, y) - pivot,
            vec2(x + w, y + h) - pivot,
            vec2(x, y + h) - pivot,
        ];
        let r = params.rotation;
        [
            vec2(
                p[0].x * r.cos() - p[0].y * r.sin(),
                p[0].x * r.sin() + p[0].y * r.cos(),
            ) + m,
            vec2(
                p[1].x * r.cos() - p[1].y * r.sin(),
                p[1].x * r.sin() + p[1].y * r.cos(),
            ) + m,
            vec2(
                p[2].x * r.cos() - p[2].y * r.sin(),
                p[2].x * r.sin() + p[2].y * r.cos(),
            ) + m,
            vec2(
                p[3].x * r.cos() - p[3].y * r.sin(),
                p[3].x * r.sin() + p[3].y * r.cos(),
            ) + m,
        ]
    };
    #[rustfmt::skip]
    let vertices = [
        Vertex::new(p[0].x, p[0].y, 0.,  sx      /width,  sy      /height, color),
        Vertex::new(p[1].x, p[1].y, 0., (sx + sw)/width,  sy      /height, color),
        Vertex::new(p[2].x, p[2].y, 0., (sx + sw)/width, (sy + sh)/height, color),
        Vertex::new(p[3].x, p[3].y, 0.,  sx      /width, (sy + sh)/height, color),
    ];
    let indices: [u16; 6] = [0, 1, 2, 0, 2, 3];

    context.set_gl_texture(Some(texture));
    context.gl.draw_mode(DrawMode::Triangles);
    context.gl.geometry(&vertices, &indices);
}

/// Texture, data stored in GPU memory
#[derive(Clone, Debug, PartialEq)]
pub struct Texture2D {
    pub texture: TextureHandle,
}

impl Drop for TextureSlotGuarded {
    fn drop(&mut self) {
        let ctx = get_context();
        ctx.textures.schedule_removed(self.0);
    }
}

impl Texture2D {
    pub fn weak_clone(&self) -> Texture2D {
        match &self.texture {
            TextureHandle::Unmanaged(id) => Texture2D::unmanaged(*id),
            TextureHandle::Managed(t) => Texture2D {
                texture: TextureHandle::ManagedWeak(t.0),
            },
            TextureHandle::ManagedWeak(t) => Texture2D {
                texture: TextureHandle::ManagedWeak(*t),
            },
        }
    }
    pub(crate) const fn unmanaged(texture: miniquad::TextureId) -> Texture2D {
        Texture2D {
            texture: TextureHandle::Unmanaged(texture),
        }
    }
    /// Creates an empty Texture2D.
    ///
    /// # Example
    /// ```no_run
    /// # use rayquad::prelude::*;
    /// # fn main() { rayquad::Window::new("test", game()); }
    /// # async fn game() {
    /// let texture = Texture2D::empty();
    /// # }
    /// ```
    pub fn empty() -> Texture2D {
        let ctx = get_context();

        Texture2D::unmanaged(ctx.gl.white_texture)
    }

    /// Creates a Texture2D from PNG encoded bytes.
    pub fn from_png_bytes(bytes: &[u8]) -> Result<Texture2D, Error> {
        let (width, height, bytes) = decode_png_rgba8(bytes)?;

        Ok(Self::from_rgba8(width, height, &bytes))
    }

    /// Creates a Texture2D from QOI encoded bytes.
    pub fn from_qoi_bytes(bytes: &[u8]) -> Result<Texture2D, Error> {
        let (width, height, bytes) = decode_qoi_rgba8(bytes)?;

        Ok(Self::from_rgba8(width, height, &bytes))
    }

    /// Creates a Texture2D from PNG or QOI encoded bytes, detecting the format from its header.
    pub fn from_file_bytes(bytes: &[u8]) -> Result<Texture2D, Error> {
        let (width, height, bytes) = decode_image_rgba8(bytes)?;

        Ok(Self::from_rgba8(width, height, &bytes))
    }

    /// Creates a Texture2D from an [Image].
    pub fn from_image(image: &Image) -> Texture2D {
        Texture2D::from_rgba8(image.width, image.height, &image.bytes)
    }

    /// Creates a Texture2D from a miniquad
    /// [Texture](https://docs.rs/miniquad/0.3.0-alpha/miniquad/graphics/struct.Texture.html)
    pub const fn from_miniquad_texture(texture: miniquad::TextureId) -> Texture2D {
        Texture2D {
            texture: TextureHandle::Unmanaged(texture),
        }
    }

    /// Creates a Texture2D from a slice of bytes in an R,G,B,A sequence,
    /// with the given width and height.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rayquad::prelude::*;
    /// # fn main() { rayquad::Window::new("test", game()); }
    /// # async fn game() {
    /// // Create a 2x2 texture from a byte slice with 4 rgba pixels
    /// let bytes: Vec<u8> = vec![255, 0, 0, 192, 0, 255, 0, 192, 0, 0, 255, 192, 255, 255, 255, 192];
    /// let texture = Texture2D::from_rgba8(2, 2, &bytes);
    /// # }
    /// ```
    pub fn from_rgba8(width: u16, height: u16, bytes: &[u8]) -> Texture2D {
        assert_eq!(width as usize * height as usize * 4, bytes.len());

        let ctx = get_context();
        let filter = ctx.default_filter_mode;
        let texture = get_quad_context().new_texture_from_data_and_format(
            bytes,
            miniquad::TextureParams {
                kind: miniquad::TextureKind::Texture2D,
                width: width as _,
                height: height as _,
                format: miniquad::TextureFormat::RGBA8,
                wrap: miniquad::TextureWrap::Clamp,
                min_filter: filter,
                mag_filter: filter,
                mipmap_filter: miniquad::MipmapFilterMode::None,
                allocate_mipmaps: false,
                sample_count: 1,
            },
        );
        let texture = ctx.textures.store_texture(texture);

        Texture2D { texture }
    }

    /// Uploads [Image] data to this texture.
    pub fn update(&self, image: &Image) {
        let ctx = get_quad_context();
        let id = self.raw_miniquad_id();
        let (width, height) = ctx.texture_size(id);

        assert_eq!(width, image.width as u32);
        assert_eq!(height, image.height as u32);

        ctx.texture_update_part(id, 0, 0, width as _, height as _, &image.bytes);
    }

    // Updates the texture from an array of bytes.
    pub fn update_from_bytes(&self, width: u32, height: u32, bytes: &[u8]) {
        let ctx = get_quad_context();
        let id = self.raw_miniquad_id();
        let (texture_width, texture_height) = ctx.texture_size(id);

        assert_eq!(texture_width, width);
        assert_eq!(texture_height, height);

        ctx.texture_update_part(id, 0, 0, width as _, height as _, bytes);
    }

    /// Uploads [Image] data to part of this texture.
    pub fn update_part(
        &self,
        image: &Image,
        x_offset: i32,
        y_offset: i32,
        width: i32,
        height: i32,
    ) {
        let ctx = get_quad_context();

        ctx.texture_update_part(
            self.raw_miniquad_id(),
            x_offset,
            y_offset,
            width,
            height,
            &image.bytes,
        );
    }

    /// Returns the width of this texture.
    pub fn width(&self) -> f32 {
        let ctx = get_quad_context();
        let (width, _) = ctx.texture_size(self.raw_miniquad_id());

        width as f32
    }

    /// Returns the height of this texture.
    pub fn height(&self) -> f32 {
        let ctx = get_quad_context();
        let (_, height) = ctx.texture_size(self.raw_miniquad_id());

        height as f32
    }

    pub fn size(&self) -> Vec2 {
        let ctx = get_quad_context();
        let (width, height) = ctx.texture_size(self.raw_miniquad_id());

        vec2(width as f32, height as f32)
    }

    /// Sets the [FilterMode] of this texture.
    ///
    /// Use Nearest if you need integer-ratio scaling for pixel art, for example.
    ///
    /// # Example
    /// ```no_run
    /// # use rayquad::prelude::*;
    /// # fn main() { rayquad::Window::new("test", game()); }
    /// # async fn game() {
    /// let texture = Texture2D::empty();
    /// texture.set_filter(FilterMode::Linear);
    /// # }
    /// ```
    pub fn set_filter(&self, filter_mode: FilterMode) {
        let ctx = get_quad_context();

        ctx.texture_set_filter(
            self.raw_miniquad_id(),
            filter_mode,
            miniquad::MipmapFilterMode::None,
        );
    }

    /// Returns the handle for this texture.
    pub fn raw_miniquad_id(&self) -> miniquad::TextureId {
        let ctx = get_context();

        ctx.raw_miniquad_id(&self.texture)
    }

    /// Updates this texture from the screen.
    #[allow(unreachable_patterns)]
    pub fn grab_screen(&self) {
        use miniquad::*;
        let texture = self.raw_miniquad_id();
        let ctx = get_quad_context();
        let params = ctx.texture_params(texture);
        let raw_id = match unsafe { ctx.texture_raw_id(texture) } {
            miniquad::RawId::OpenGl(id) => id,
            _ => unimplemented!(),
        };
        let internal_format = match params.format {
            TextureFormat::RGB8 => miniquad::gl::GL_RGB,
            TextureFormat::RGBA8 => miniquad::gl::GL_RGBA,
            TextureFormat::RGBA16F => miniquad::gl::GL_RGBA,
            TextureFormat::Depth => miniquad::gl::GL_DEPTH_COMPONENT,
            TextureFormat::Depth32 => miniquad::gl::GL_DEPTH_COMPONENT,
            TextureFormat::Alpha => miniquad::gl::GL_R8,
        };
        unsafe {
            // Bypassing miniquad's binding cache: remember what was bound so we can put it back,
            // otherwise the cache keeps believing the old texture is bound on this unit.
            let mut previous = 0i32;
            gl::glGetIntegerv(0x8069, &mut previous);
            gl::glBindTexture(gl::GL_TEXTURE_2D, raw_id);
            gl::glCopyTexImage2D(
                gl::GL_TEXTURE_2D,
                0,
                internal_format,
                0,
                0,
                params.width as _,
                params.height as _,
                0,
            );
            gl::glBindTexture(gl::GL_TEXTURE_2D, previous as _);
        }
    }

    /// Returns an [Image] from the pixel data in this texture.
    ///
    /// This operation can be expensive.
    pub fn get_texture_data(&self) -> Image {
        let ctx = get_quad_context();
        let (width, height) = ctx.texture_size(self.raw_miniquad_id());
        let mut image = Image {
            width: width as _,
            height: height as _,
            bytes: vec![0; width as usize * height as usize * 4],
        };
        ctx.texture_read_pixels(self.raw_miniquad_id(), &mut image.bytes);
        image
    }
}

pub fn set_default_filter_mode(filter: FilterMode) {
    let context = get_context();

    context.default_filter_mode = filter;
}

#[cfg(test)]
mod png_tests {
    use super::*;

    /// CRC-32 (ISO-HDLC), as used by PNG chunks.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    /// A PNG header for an 8-bit RGBA image, followed by an empty IDAT and IEND.
    fn png_header_only(width: u32, height: u32) -> Vec<u8> {
        let mut png = PNG_MAGIC.to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // depth 8, RGBA, deflate, adaptive, no interlace
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &[]);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn oversized_png_is_rejected_before_allocation() {
        // 65535x65535 passes the u16 checks but would need about 16 GiB.
        let err = decode_png_rgba8(&png_header_only(65535, 65535)).unwrap_err();
        assert!(
            matches!(err, Error::UnknownError(msg) if msg.contains("MAX_PNG_PIXELS")),
            "{err:?}"
        );
        // One pixel over the cap.
        assert!(decode_png_rgba8(&png_header_only(8192, 8193)).is_err());
    }

    #[test]
    fn png_at_the_cap_passes_the_size_check() {
        // 8192x8192 is exactly the cap; it must fail later (no pixel data), not on size.
        let err = decode_png_rgba8(&png_header_only(8192, 8192)).unwrap_err();
        assert!(
            !matches!(err, Error::UnknownError(msg) if msg.contains("MAX_PNG_PIXELS")),
            "{err:?}"
        );
    }

    #[test]
    fn rgb_fast_path_matches_png_crate_for_every_filter() {
        let (w, h) = (37u32, 23u32);
        let rgb: Vec<u8> = (0..w * h * 3)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 ^ (i / 7) as u8)
            .collect();
        for filter in [
            png::Filter::NoFilter,
            png::Filter::Sub,
            png::Filter::Up,
            png::Filter::Avg,
            png::Filter::Paeth,
            png::Filter::Adaptive,
        ] {
            let mut encoded = Vec::new();
            let mut encoder = png::Encoder::new(&mut encoded, w, h);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_filter(filter);
            encoder.write_header().unwrap().write_image_data(&rgb).unwrap();

            let fast = png_rgb::decode(&encoded).unwrap().expect("RGB8 takes the fast path");
            let general = decode_png_rgba8_general(&encoded).unwrap();
            assert!(fast == general, "{filter:?}");
        }
    }
}
