//! Draws NV12 pictures with OpenGL inside an egui paint callback.

use crate::media::Frame;
use eframe::{
    egui_glow::ShaderVersion,
    glow::{self, HasContext},
};
use std::sync::Arc;

#[derive(Default)]
pub struct VideoRenderer {
    gl: Option<GlState>,
    uploaded: Option<Arc<Frame>>,
}

struct GlState {
    program: glow::Program,
    vertex_array: glow::VertexArray,
    luma: Plane,
    chroma: Plane,
}

struct Plane {
    texture: glow::Texture,
    size: (i32, i32),
}

const VERTEX: &str = r#"
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    uv = vec2(p.x, 1.0 - p.y);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

// BT.709, limited range.
const FRAGMENT: &str = r#"
uniform sampler2D luma;
uniform sampler2D chroma;
in vec2 uv;
out vec4 color;
void main() {
    float y = (texture(luma, uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    vec2 c = (texture(chroma, uv).rg - 128.0 / 255.0) * (255.0 / 224.0);
    vec3 rgb = vec3(
        y + 1.5748 * c.y,
        y - 0.1873 * c.x - 0.4681 * c.y,
        y + 1.8556 * c.x);
    color = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
"#;

impl VideoRenderer {
    /// The caller has already set the viewport to the target rectangle.
    pub fn paint(&mut self, gl: &glow::Context, frame: &Arc<Frame>) {
        if self.gl.is_none() {
            match unsafe { GlState::new(gl) } {
                Ok(s) => self.gl = Some(s),
                Err(e) => {
                    eprintln!("OpenGL: {e}");
                    return;
                }
            }
        }
        let state = self.gl.as_mut().unwrap();
        unsafe {
            if !self.uploaded.as_ref().is_some_and(|u| Arc::ptr_eq(u, frame)) {
                let (w, h) = (frame.width as i32, frame.height as i32);
                let stride = frame.stride as i32;
                state.luma.upload(gl, (w, h), stride, glow::R8, glow::RED, &frame.data);
                let half = ((w + 1) / 2, (h + 1) / 2);
                state.chroma.upload(gl, half, stride / 2, glow::RG8, glow::RG, &frame.data[frame.uv_offset..]);
                self.uploaded = Some(frame.clone());
            }
            gl.disable(glow::BLEND);
            gl.use_program(Some(state.program));
            gl.bind_vertex_array(Some(state.vertex_array));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(state.chroma.texture));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(state.luma.texture));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        self.uploaded = None;
        if let Some(s) = self.gl.take() {
            unsafe {
                gl.delete_program(s.program);
                gl.delete_vertex_array(s.vertex_array);
                gl.delete_texture(s.luma.texture);
                gl.delete_texture(s.chroma.texture);
            }
        }
    }
}

impl GlState {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let header = if ShaderVersion::get(gl).is_embedded() {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 330 core\n"
        };
        unsafe {
            let program = gl.create_program()?;
            for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(shader, &format!("{header}{source}"));
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    return Err(gl.get_shader_info_log(shader));
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(gl.get_program_info_log(program));
            }
            gl.use_program(Some(program));
            for (unit, name) in ["luma", "chroma"].iter().enumerate() {
                gl.uniform_1_i32(gl.get_uniform_location(program, name).as_ref(), unit as i32);
            }
            Ok(Self {
                program,
                vertex_array: gl.create_vertex_array()?,
                luma: Plane::new(gl)?,
                chroma: Plane::new(gl)?,
            })
        }
    }
}

impl Plane {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        unsafe {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for (key, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, key, value as i32);
            }
            Ok(Self { texture, size: (0, 0) })
        }
    }

    unsafe fn upload(
        &mut self,
        gl: &glow::Context,
        size: (i32, i32),
        row: i32,
        internal: u32,
        format: u32,
        data: &[u8],
    ) {
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row);
            let pixels = glow::PixelUnpackData::Slice(Some(data));
            if self.size != size {
                self.size = size;
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    internal as i32,
                    size.0,
                    size.1,
                    0,
                    format,
                    glow::UNSIGNED_BYTE,
                    pixels,
                );
            } else {
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, size.0, size.1, format, glow::UNSIGNED_BYTE, pixels);
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        }
    }
}
