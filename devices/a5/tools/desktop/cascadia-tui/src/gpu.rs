// The TUI on the iPad's screen: a ratatui backend drawing its cells with
// GLES2 (the SGX, Mesa's sgx driver) into a GBM surface that KMS scans out,
// and the touchscreen and keyboards read from evdev.
//
// A frame is one draw: every cell's background and glyph a quad, glyphs from
// an atlas DejaVu Sans Mono is rasterized into as they come (fontdue), box
// drawing and block characters made of rectangles so borders and gauges
// meet across cells.  The fragment program is a texel's alpha times the
// colour -- a handful of F16 instructions.
use drm::control::{connector, crtc, framebuffer, Device as _, Mode, PageFlipFlags};
use gbm::AsRaw;
use glow::HasContext;
use glutin::config::{Config, ConfigTemplateBuilder};
use glutin::context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext, Version};
use glutin::display::{Display, DisplayApiPreference};
use glutin::prelude::*;
use glutin::surface::{Surface, SurfaceAttributesBuilder, WindowSurface};
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use std::collections::{HashMap, HashSet};
use std::io;
use std::num::NonZeroU32;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::app::Ev;

const FONT: &str = "/usr/share/fonts/dejavu/DejaVuSansMono.ttf";
const FONT_BOLD: &str = "/usr/share/fonts/dejavu/DejaVuSansMono-Bold.ttf";
const ATLAS: u32 = 1024;

/// The grid on the screen: the screen's pixels, the quarter turns the grid
/// is drawn at (clockwise), the cell's pixels and the cells.  Shared by the
/// drawing and the touch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geom {
    pub pw: u32,
    pub ph: u32,
    pub rot: u8,
    pub cw: u32,
    pub ch: u32,
    pub cols: u16,
    pub rows: u16,
}

impl Geom {
    fn new(pw: u32, ph: u32, rot: u8, cw: u32, ch: u32) -> Geom {
        let mut g = Geom { pw, ph, rot: rot % 4, cw, ch, cols: 0, rows: 0 };
        let (lw, lh) = g.logical();
        (g.cols, g.rows) = ((lw / cw) as u16, (lh / ch) as u16);
        g
    }

    /// The grid's pixels: the screen's, swapped on its side.
    fn logical(&self) -> (u32, u32) {
        if self.rot % 2 == 1 { (self.ph, self.pw) } else { (self.pw, self.ph) }
    }

    /// The grid's top left: what the cells leave split as a margin.
    fn origin(&self) -> (i32, i32) {
        let (lw, lh) = self.logical();
        ((lw as i32 - (self.cw * self.cols as u32) as i32) / 2, (lh as i32 - (self.ch * self.rows as u32) as i32) / 2)
    }

    /// The turn's cosine and sine (clockwise: a negative angle).
    fn turn(&self) -> (f32, f32) {
        [(1.0, 0.0), (0.0, -1.0), (-1.0, 0.0), (0.0, 1.0)][self.rot as usize]
    }

    /// A screen pixel as the grid's: the turn undone.
    fn to_logical(&self, (x, y): (i32, i32)) -> (i32, i32) {
        let (c, s) = self.turn();
        let (nx, ny) = (2.0 * x as f32 / self.pw as f32 - 1.0, 1.0 - 2.0 * y as f32 / self.ph as f32);
        let (lx, ly) = (c * nx + s * ny, -s * nx + c * ny);
        let (lw, lh) = self.logical();
        (((lx + 1.0) / 2.0 * lw as f32) as i32, ((1.0 - ly) / 2.0 * lh as f32) as i32)
    }

    /// The cell under a screen pixel.
    fn cell(&self, p: (i32, i32)) -> (u16, u16) {
        let (x, y) = self.to_logical(p);
        let (ox, oy) = self.origin();
        (((x - ox) / self.cw as i32).clamp(0, self.cols as i32 - 1) as u16, ((y - oy) / self.ch as i32).clamp(0, self.rows as i32 - 1) as u16)
    }
}

fn err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

#[derive(Clone)]
struct Card(Rc<std::fs::File>);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl drm::control::Device for Card {}

/// The screen: KMS's output, GBM's surface, EGL's context on it.
struct Kms {
    card: Card,
    crtc: crtc::Handle,
    conn: connector::Handle,
    mode: Mode,
    // (dropped in this order: the GL side before the GBM side it draws into)
    ctx: PossiblyCurrentContext,
    egl: Surface<WindowSurface>,
    surf: gbm::Surface<framebuffer::Handle>,
    _gbm: gbm::Device<Card>,
    shown: Option<gbm::BufferObject<framebuffer::Handle>>,
    w: u32,
    h: u32,
}

impl Kms {
    fn open() -> io::Result<(Kms, glow::Context)> {
        let card = Card(Rc::new(std::fs::OpenOptions::new().read(true).write(true).open("/dev/dri/card0")?));
        let res = card.resource_handles()?;
        let info = res
            .connectors()
            .iter()
            .filter_map(|&c| card.get_connector(c, false).ok())
            .find(|c| c.state() == connector::State::Connected)
            .ok_or_else(|| err("no connected display"))?;
        let mode = *info.modes().iter().find(|m| m.mode_type().contains(drm::control::ModeTypeFlags::PREFERRED)).or(info.modes().first()).ok_or_else(|| err("no mode"))?;
        let crtc = info
            .current_encoder()
            .and_then(|e| card.get_encoder(e).ok())
            .and_then(|e| e.crtc())
            .or_else(|| res.crtcs().first().copied())
            .ok_or_else(|| err("no crtc"))?;
        let (w, h) = (mode.size().0 as u32, mode.size().1 as u32);
        let gbm = gbm::Device::new(card.clone())?;
        let surf = gbm
            .create_surface::<framebuffer::Handle>(w, h, gbm::Format::Xrgb8888, gbm::BufferObjectFlags::SCANOUT | gbm::BufferObjectFlags::RENDERING)
            .map_err(err)?;
        let display = unsafe {
            let h = raw_window_handle::GbmDisplayHandle::new(NonNull::new(gbm.as_raw() as *mut std::ffi::c_void).unwrap());
            Display::new(raw_window_handle::RawDisplayHandle::Gbm(h), DisplayApiPreference::Egl).map_err(err)?
        };
        // (an XRGB surface: a config without alpha whose visual is it)
        let xrgb = drm::buffer::DrmFourcc::Xrgb8888 as u32;
        let config = unsafe { display.find_configs(ConfigTemplateBuilder::new().with_alpha_size(0).with_transparency(false).build()) }
            .map_err(err)?
            .find(|c| matches!(c, Config::Egl(e) if e.native_visual() == xrgb))
            .ok_or_else(|| err("no EGL config for XRGB8888"))?;
        let attrs = ContextAttributesBuilder::new().with_context_api(ContextApi::Gles(Some(Version::new(2, 0)))).build(None);
        let nc = unsafe { display.create_context(&config, &attrs) }.map_err(err)?;
        let win = raw_window_handle::GbmWindowHandle::new(NonNull::new(surf.as_raw() as *mut std::ffi::c_void).unwrap());
        let sattrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_window_handle::RawWindowHandle::Gbm(win),
            NonZeroU32::new(w).unwrap(),
            NonZeroU32::new(h).unwrap(),
        );
        let egl = unsafe { display.create_window_surface(&config, &sattrs) }.map_err(err)?;
        let ctx = nc.make_current(&egl).map_err(err)?;
        let gl = unsafe { glow::Context::from_loader_function_cstr(|s| display.get_proc_address(s)) };
        Ok((Kms { card, crtc, conn: info.handle(), mode, ctx, egl, surf, _gbm: gbm, shown: None, w, h }, gl))
    }

    /// The frame GL drew onto the screen: the first by setting the mode, the
    /// rest by a page flip, waited for (the buffer shown before goes back).
    fn present(&mut self) -> io::Result<()> {
        self.egl.swap_buffers(&self.ctx).map_err(err)?;
        let mut bo = unsafe { self.surf.lock_front_buffer() }.map_err(err)?;
        let fb = match bo.userdata() {
            Some(fb) => *fb,
            None => {
                let fb = self.card.add_framebuffer(&bo, 24, 32)?;
                bo.set_userdata(fb);
                fb
            }
        };
        if self.shown.is_none() {
            self.card.set_crtc(self.crtc, Some(fb), (0, 0), &[self.conn], Some(self.mode)).map_err(|e| {
                err(format!("cannot show on the screen ({e}): is another program on it? (the panel: pkill cascadia-panel)"))
            })?;
        } else {
            self.card.page_flip(self.crtc, fb, PageFlipFlags::EVENT, None)?;
            'wait: loop {
                for e in self.card.receive_events()? {
                    if let drm::control::Event::PageFlip(_) = e {
                        break 'wait;
                    }
                }
            }
        }
        self.shown = Some(bo);
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Glyph {
    u: u16,
    v: u16,
    w: u16,
    h: u16,
    x: i16, // from the cell's left
    y: i16, // from the cell's top
}

/// A vertex: pixels, the atlas's normalized coordinates, RGBA.
#[repr(C)]
#[derive(Clone, Copy)]
struct V {
    x: i16,
    y: i16,
    u: u16,
    v: u16,
    c: [u8; 4],
}

struct Gl {
    gl: glow::Context,
    tex: glow::Texture,
    vbo: glow::Buffer,
    ibo: glow::Buffer,
    view: glow::UniformLocation,
    turn: glow::UniformLocation,
    files: [Vec<u8>; 2],
    fonts: [fontdue::Font; 2],
    px: f32,
    cw: u32,
    ch: u32,
    ascent: f32,
    glyphs: HashMap<(char, bool), Option<Glyph>>,
    pen: (u32, u32, u32), // the atlas's next x, y and its row's height
}

const MAX_QUADS: usize = 16383; // 16-bit indices

// (turn: the grid's quarter turn's cosine and sine, applied in clip space)
const VS: &str = "attribute vec2 p; attribute vec2 t; attribute vec4 c;
uniform vec2 view; uniform vec2 turn; varying vec2 vt; varying vec4 vc;
void main() { vt = t; vc = c; vec2 n = vec2(p.x * view.x - 1.0, 1.0 - p.y * view.y);
  gl_Position = vec4(turn.x * n.x - turn.y * n.y, turn.y * n.x + turn.x * n.y, 0.0, 1.0); }";
const FS: &str = "precision mediump float; uniform sampler2D a; varying vec2 vt; varying vec4 vc;
void main() { gl_FragColor = vec4(vc.rgb, vc.a * texture2D(a, vt).a); }";

impl Gl {
    fn fonts(files: &[Vec<u8>; 2], px: f32) -> io::Result<[fontdue::Font; 2]> {
        let font = |b: &Vec<u8>| fontdue::Font::from_bytes(b.as_slice(), fontdue::FontSettings { scale: px, ..Default::default() }).map_err(err);
        Ok([font(&files[0])?, font(&files[1])?])
    }

    /// The font at `px`: the cell measured again, the atlas emptied.
    fn set_font(&mut self, px: f32) -> io::Result<()> {
        self.fonts = Gl::fonts(&self.files, px)?;
        let lm = self.fonts[0].horizontal_line_metrics(px).ok_or_else(|| err("no line metrics"))?;
        self.px = px;
        self.cw = self.fonts[0].metrics('M', px).advance_width.round().max(1.0) as u32;
        self.ch = lm.new_line_size.ceil().max(1.0) as u32;
        self.ascent = lm.ascent;
        self.glyphs.clear();
        self.pen = (8, 0, 0);
        // the atlas: RGBA white, coverage in alpha; its corner opaque, for
        // the backgrounds and rectangles
        let mut px0 = vec![0u8; (ATLAS * ATLAS * 4) as usize];
        for y in 0..4 {
            for x in 0..4 {
                px0[((y * ATLAS + x) * 4) as usize..][..4].copy_from_slice(&[255; 4]);
            }
        }
        unsafe {
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.tex));
            self.gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA as i32, ATLAS as i32, ATLAS as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&px0)));
        }
        Ok(())
    }

    fn new(gl: glow::Context, px: f32) -> io::Result<Gl> {
        let files = [std::fs::read(FONT)?, std::fs::read(FONT_BOLD)?];
        let fonts = Gl::fonts(&files, px)?;
        unsafe {
            let prog = gl.create_program().map_err(err)?;
            for (ty, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                let s = gl.create_shader(ty).map_err(err)?;
                gl.shader_source(s, src);
                gl.compile_shader(s);
                if !gl.get_shader_compile_status(s) {
                    return Err(err(gl.get_shader_info_log(s)));
                }
                gl.attach_shader(prog, s);
            }
            for (i, n) in ["p", "t", "c"].iter().enumerate() {
                gl.bind_attrib_location(prog, i as u32, n);
            }
            gl.link_program(prog);
            if !gl.get_program_link_status(prog) {
                return Err(err(gl.get_program_info_log(prog)));
            }
            gl.use_program(Some(prog));
            let view = gl.get_uniform_location(prog, "view").ok_or_else(|| err("no view uniform"))?;
            let turn = gl.get_uniform_location(prog, "turn").ok_or_else(|| err("no turn uniform"))?;
            let tex = gl.create_texture().map_err(err)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            for (p, v) in [(glow::TEXTURE_MIN_FILTER, glow::NEAREST), (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE), (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE)] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
            }
            let vbo = gl.create_buffer().map_err(err)?;
            let ibo = gl.create_buffer().map_err(err)?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ibo));
            let idx: Vec<u16> = (0..MAX_QUADS as u16).flat_map(|q| [0, 1, 2, 2, 1, 3].map(|i| q * 4 + i)).collect();
            gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, as_bytes(&idx), glow::STATIC_DRAW);
            let stride = std::mem::size_of::<V>() as i32;
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::SHORT, false, stride, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::UNSIGNED_SHORT, true, stride, 4);
            gl.enable_vertex_attrib_array(2);
            gl.vertex_attrib_pointer_f32(2, 4, glow::UNSIGNED_BYTE, true, stride, 8);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            let mut g = Gl { gl, tex, vbo, ibo, view, turn, files, fonts, px, cw: 1, ch: 1, ascent: 0.0, glyphs: HashMap::new(), pen: (8, 0, 0) };
            g.set_font(px)?;
            Ok(g)
        }
    }

    /// The glyph in the atlas, rasterized the first time (None: blank, or no room).
    fn glyph(&mut self, c: char, bold: bool) -> Option<Glyph> {
        if let Some(g) = self.glyphs.get(&(c, bold)) {
            return *g;
        }
        let (m, cov) = self.fonts[bold as usize].rasterize(c, self.px);
        let g = (m.width > 0 && m.height > 0).then(|| ()).and_then(|_| {
            let (w, h) = (m.width as u32, m.height as u32);
            let (mut x, mut y, mut rh) = self.pen;
            if x + w + 1 > ATLAS {
                (x, y, rh) = (0, y + rh + 1, 0);
            }
            if y + h > ATLAS {
                return None; // shortcut: a full atlas draws no more new glyphs; a ~4000-glyph screen fills a tenth of it
            }
            let rgba: Vec<u8> = cov.iter().flat_map(|&a| [255, 255, 255, a]).collect();
            unsafe {
                self.gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, x as i32, y as i32, w as i32, h as i32, glow::RGBA, glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&rgba)));
            }
            self.pen = (x + w + 1, y, rh.max(h));
            Some(Glyph {
                u: x as u16,
                v: y as u16,
                w: w as u16,
                h: h as u16,
                x: m.xmin as i16,
                y: (self.ascent.round() as i32 - m.ymin - h as i32) as i16,
            })
        });
        self.glyphs.insert((c, bold), g);
        g
    }
}

fn as_bytes<T>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

/// The atlas's normalized coordinate of a texel's edge.
fn tc(p: u32) -> u16 {
    ((p as u64 * 65535) / ATLAS as u64) as u16
}

fn quad(out: &mut Vec<V>, x: i32, y: i32, w: i32, h: i32, uv: (u32, u32, u32, u32), c: [u8; 4]) {
    if w <= 0 || h <= 0 {
        return;
    }
    let (u0, v0, u1, v1) = (tc(uv.0), tc(uv.1), tc(uv.2), tc(uv.3));
    let (x0, y0, x1, y1) = (x as i16, y as i16, (x + w) as i16, (y + h) as i16);
    out.extend([
        V { x: x0, y: y0, u: u0, v: v0, c },
        V { x: x1, y: y0, u: u1, v: v0, c },
        V { x: x0, y: y1, u: u0, v: v1, c },
        V { x: x1, y: y1, u: u1, v: v1, c },
    ]);
}

/// A solid rectangle: the atlas's opaque corner.
fn rect(out: &mut Vec<V>, x: i32, y: i32, w: i32, h: i32, c: [u8; 4]) {
    quad(out, x, y, w, h, (1, 1, 2, 2), c);
}

/// Box drawing and block characters as rectangles in a w x h cell: true if
/// c is one.  Lines: (left, right, up, down), 1 light, 2 heavy or double.
fn shape(out: &mut Vec<V>, ch: char, x: i32, y: i32, w: i32, h: i32, c: [u8; 4]) -> bool {
    let lines: Option<[u8; 4]> = match ch {
        '─' => Some([1, 1, 0, 0]),
        '━' | '═' => Some([2, 2, 0, 0]),
        '│' => Some([0, 0, 1, 1]),
        '┃' | '║' => Some([0, 0, 2, 2]),
        '┌' | '╭' => Some([0, 1, 0, 1]),
        '┐' | '╮' => Some([1, 0, 0, 1]),
        '└' | '╰' => Some([0, 1, 1, 0]),
        '┘' | '╯' => Some([1, 0, 1, 0]),
        '├' => Some([0, 1, 1, 1]),
        '┤' => Some([1, 0, 1, 1]),
        '┬' => Some([1, 1, 0, 1]),
        '┴' => Some([1, 1, 1, 0]),
        '┼' => Some([1, 1, 1, 1]),
        '┏' | '╔' => Some([0, 2, 0, 2]),
        '┓' | '╗' => Some([2, 0, 0, 2]),
        '┗' | '╚' => Some([0, 2, 2, 0]),
        '┛' | '╝' => Some([2, 0, 2, 0]),
        '┣' | '╠' => Some([0, 2, 2, 2]),
        '┫' | '╣' => Some([2, 0, 2, 2]),
        '┳' | '╦' => Some([2, 2, 0, 2]),
        '┻' | '╩' => Some([2, 2, 2, 0]),
        '╋' | '╬' => Some([2, 2, 2, 2]),
        _ => None,
    };
    if let Some([l, r, u, d]) = lines {
        let t = |k: u8| (h / 16).max(1) * k as i32;
        let (cx, cy) = (x + w / 2, y + h / 2);
        let th = t(l.max(r).max(1));
        let tv = t(u.max(d).max(1));
        // the halves overlap at the centre by the other line's thickness
        if l > 0 { rect(out, x, cy - t(l) / 2, w / 2 + tv - tv / 2, t(l), c); }
        if r > 0 { rect(out, cx - tv / 2, cy - t(r) / 2, x + w - (cx - tv / 2), t(r), c); }
        if u > 0 { rect(out, cx - t(u) / 2, y, t(u), h / 2 + th - th / 2, c); }
        if d > 0 { rect(out, cx - t(d) / 2, cy - th / 2, t(d), y + h - (cy - th / 2), c); }
        return true;
    }
    let eighth = |n: i32, of: i32| of * n / 8;
    match ch {
        '█' => rect(out, x, y, w, h, c),
        '▀' => rect(out, x, y, w, h / 2, c),
        '▄' => rect(out, x, y + h / 2, w, h - h / 2, c),
        '▌' => rect(out, x, y, w / 2, h, c),
        '▐' => rect(out, x + w / 2, y, w - w / 2, h, c),
        '▁'..='▇' => {
            let n = ch as i32 - '▁' as i32 + 1;
            rect(out, x, y + h - eighth(n, h), w, eighth(n, h), c)
        }
        '▉'..='▏' => {
            let n = 8 - (ch as i32 - '▉' as i32 + 1);
            rect(out, x, y, eighth(n, w), h, c)
        }
        '░' | '▒' | '▓' => {
            let a = [64u16, 128, 192][(ch as u32 - '░' as u32) as usize];
            rect(out, x, y, w, h, [c[0], c[1], c[2], (c[3] as u16 * a / 255) as u8])
        }
        _ => return false,
    }
    true
}

fn rgb(c: Color, default: [u8; 3]) -> [u8; 3] {
    const ANSI: [[u8; 3]; 16] = [
        [0, 0, 0], [205, 49, 49], [13, 188, 121], [229, 229, 16], [36, 114, 200], [188, 63, 188], [17, 168, 205], [229, 229, 229],
        [102, 102, 102], [241, 76, 76], [35, 209, 139], [245, 245, 67], [59, 142, 234], [214, 112, 214], [41, 184, 219], [255, 255, 255],
    ];
    match c {
        Color::Reset => default,
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Indexed(i) => match i {
            0..=15 => ANSI[i as usize],
            16..=231 => {
                let k = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                let i = i - 16;
                [k(i / 36), k(i / 6 % 6), k(i % 6)]
            }
            _ => [8 + (i - 232) * 10; 3],
        },
        Color::Black => ANSI[0],
        Color::Red => ANSI[1],
        Color::Green => ANSI[2],
        Color::Yellow => ANSI[3],
        Color::Blue => ANSI[4],
        Color::Magenta => ANSI[5],
        Color::Cyan => ANSI[6],
        Color::Gray => ANSI[7],
        Color::DarkGray => ANSI[8],
        Color::LightRed => ANSI[9],
        Color::LightGreen => ANSI[10],
        Color::LightYellow => ANSI[11],
        Color::LightBlue => ANSI[12],
        Color::LightMagenta => ANSI[13],
        Color::LightCyan => ANSI[14],
        Color::White => ANSI[15],
    }
}

pub struct GpuBackend {
    kms: Kms,
    gl: Gl,
    geom: Geom,
    cols: u16,
    rows: u16,
    bg: [u8; 3],
    fg: [u8; 3],
    accent: [u8; 3],
    cells: Vec<Cell>,
    cursor: Position,
    cursor_on: bool,
    verts: Vec<V>,
    /// the next frame's pixels into /tmp/tui.rgba
    pub snap: bool,
}

/// The screen as a backend, and its input.
pub fn open(px: f32) -> io::Result<(GpuBackend, Input)> {
    let (kms, glc) = Kms::open()?;
    let gl = Gl::new(glc, px)?;
    let geom = Geom::new(kms.w, kms.h, 0, gl.cw, gl.ch);
    let input = Input::new(geom);
    let b = GpuBackend {
        geom,
        cols: geom.cols,
        rows: geom.rows,
        bg: [0x14, 0x12, 0x18],
        fg: [0xe6, 0xe1, 0xe5],
        accent: [0xd0, 0xbc, 0xff],
        cells: vec![Cell::default(); geom.cols as usize * geom.rows as usize],
        cursor: Position::ORIGIN,
        cursor_on: false,
        verts: vec![],
        snap: false,
        kms,
        gl,
    };
    Ok((b, input))
}

impl GpuBackend {
    /// The font size, the quarter turns, the colours behind and of the text
    /// and the cursor's: the grid made again for them (the Terminal sees its
    /// new size at the next draw).  The geometry, for the input.
    pub fn configure(&mut self, px: u32, rot: u8, bg: [u8; 3], fg: [u8; 3], accent: [u8; 3]) -> io::Result<Geom> {
        (self.bg, self.fg, self.accent) = (bg, fg, accent);
        if px as f32 != self.gl.px {
            self.gl.set_font(px as f32)?;
        }
        self.geom = Geom::new(self.kms.w, self.kms.h, rot, self.gl.cw, self.gl.ch);
        if (self.geom.cols, self.geom.rows) != (self.cols, self.rows) {
            (self.cols, self.rows) = (self.geom.cols, self.geom.rows);
            self.cells = vec![Cell::default(); self.cols as usize * self.rows as usize];
        }
        Ok(self.geom)
    }

    /// Every cell into quads, one draw (or a few, past 16-bit indices), then the flip.
    fn render(&mut self) -> io::Result<()> {
        let (cw, ch) = (self.gl.cw as i32, self.gl.ch as i32);
        let (ox, oy) = self.geom.origin();
        let (bgd, fgd) = (self.bg, self.fg);
        let mut v = std::mem::take(&mut self.verts);
        v.clear();
        for row in 0..self.rows {
            for col in 0..self.cols {
                let cell = self.cells[row as usize * self.cols as usize + col as usize].clone();
                let m = cell.modifier;
                let (mut fg, mut bg) = (rgb(cell.fg, fgd), rgb(cell.bg, bgd));
                if m.contains(Modifier::REVERSED) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if m.contains(Modifier::DIM) {
                    fg = fg.map(|x| (x as u16 * 3 / 5) as u8);
                }
                let (x, y) = (ox + col as i32 * cw, oy + row as i32 * ch);
                if bg != bgd {
                    rect(&mut v, x, y, cw, ch, [bg[0], bg[1], bg[2], 255]);
                }
                let fgc = [fg[0], fg[1], fg[2], 255];
                let Some(c) = cell.symbol().chars().next() else { continue };
                if c != ' ' && !shape(&mut v, c, x, y, cw, ch, fgc) {
                    if let Some(g) = self.gl.glyph(c, m.contains(Modifier::BOLD)) {
                        let uv = (g.u as u32, g.v as u32, (g.u + g.w) as u32, (g.v + g.h) as u32);
                        quad(&mut v, x + g.x as i32, y + g.y as i32, g.w as i32, g.h as i32, uv, fgc);
                    }
                }
                if m.contains(Modifier::UNDERLINED) {
                    rect(&mut v, x, y + ch - 2, cw, 1, fgc);
                }
            }
        }
        if self.cursor_on && self.cursor.x < self.cols && self.cursor.y < self.rows {
            let (x, y) = (ox + self.cursor.x as i32 * cw, oy + self.cursor.y as i32 * ch);
            let a = self.accent;
            rect(&mut v, x, y + ch - 3, cw, 3, [a[0], a[1], a[2], 255]);
        }
        let gl = &self.gl.gl;
        unsafe {
            gl.viewport(0, 0, self.kms.w as i32, self.kms.h as i32);
            let (lw, lh) = self.geom.logical();
            let (c, s) = self.geom.turn();
            gl.uniform_2_f32(Some(&self.gl.view), 2.0 / lw as f32, 2.0 / lh as f32);
            gl.uniform_2_f32(Some(&self.gl.turn), c, s);
            gl.clear_color(bgd[0] as f32 / 255.0, bgd[1] as f32 / 255.0, bgd[2] as f32 / 255.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.gl.tex));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.gl.vbo));
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.gl.ibo));
            for chunk in v.chunks(MAX_QUADS * 4) {
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, as_bytes(chunk), glow::STREAM_DRAW);
                gl.draw_elements(glow::TRIANGLES, (chunk.len() / 4 * 6) as i32, glow::UNSIGNED_SHORT, 0);
            }
        }
        self.verts = v;
        if std::mem::take(&mut self.snap) {
            let mut px = vec![0u8; (self.kms.w * self.kms.h * 4) as usize];
            unsafe {
                gl.read_pixels(0, 0, self.kms.w as i32, self.kms.h as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut px)));
            }
            // (GL's rows bottom up)
            let row = (self.kms.w * 4) as usize;
            let flipped: Vec<u8> = px.chunks(row).rev().flatten().copied().collect();
            let _ = std::fs::write("/tmp/tui.rgba", flipped);
        }
        self.kms.present()
    }
}

impl Backend for GpuBackend {
    type Error = io::Error;

    fn draw<'a, I: Iterator<Item = (u16, u16, &'a Cell)>>(&mut self, content: I) -> io::Result<()> {
        for (x, y, c) in content {
            if x < self.cols && y < self.rows {
                self.cells[y as usize * self.cols as usize + x as usize] = c.clone();
            }
        }
        Ok(())
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_on = false;
        Ok(())
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_on = true;
        Ok(())
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, p: P) -> io::Result<()> {
        self.cursor = p.into();
        Ok(())
    }
    fn clear(&mut self) -> io::Result<()> {
        self.cells.fill(Cell::default());
        Ok(())
    }
    fn clear_region(&mut self, _: ClearType) -> io::Result<()> {
        self.clear()
    }
    fn size(&self) -> io::Result<Size> {
        Ok(Size::new(self.cols, self.rows))
    }
    fn window_size(&mut self) -> io::Result<WindowSize> {
        let (lw, lh) = self.geom.logical();
        Ok(WindowSize { columns_rows: Size::new(self.cols, self.rows), pixels: Size::new(lw as u16, lh as u16) })
    }
    fn flush(&mut self) -> io::Result<()> {
        self.render()
    }
}

// ---- input: evdev, read directly (no libinput, no grab: the Home button's
// task-killer reads its own) ----

#[repr(C)]
struct InputEvent {
    sec: libc::c_ulong,
    usec: libc::c_ulong,
    ty: u16,
    code: u16,
    value: i32,
}

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_TOUCH: u16 = 0x14a;

const fn ioc_read(nr: u32, size: u32) -> libc::c_ulong {
    ((2u32 << 30) | (size << 16) | (('E' as u32) << 8) | nr) as libc::c_ulong
}

/// A bit of EVIOCGBIT(ev)'s map.
fn has_bit(fd: i32, ev: u32, bit: u16) -> bool {
    let mut bits = [0u8; 96];
    let n = unsafe { libc::ioctl(fd, ioc_read(0x20 + ev, bits.len() as u32) as _, bits.as_mut_ptr()) };
    n > 0 && (bits[bit as usize / 8] >> (bit % 8)) & 1 == 1
}

/// EVIOCGABS: an axis's (minimum, maximum).
fn abs_range(fd: i32, axis: u16) -> Option<(i32, i32)> {
    let mut info = [0i32; 6];
    let r = unsafe { libc::ioctl(fd, ioc_read(0x40 + axis as u32, 24) as _, info.as_mut_ptr()) };
    (r >= 0 && info[2] > info[1]).then_some((info[1], info[2]))
}

enum Kind {
    Touch { x: (u16, (i32, i32)), y: (u16, (i32, i32)) },
    Keys,
}

struct Dev {
    f: std::fs::File,
    kind: Kind,
}

pub struct Input {
    devs: Vec<Dev>,
    seen: HashSet<std::path::PathBuf>,
    scanned: Instant,
    geom: Geom,
    // the touch, in the screen's pixels: where now, where it went down, how far it scrolled, whether it is down
    at: (i32, i32),
    down: Option<(i32, i32)>,
    dragged: i32,
    pressed: bool,
    shift: bool,
    ctrl: bool,
}

impl Input {
    fn new(geom: Geom) -> Input {
        let mut i = Input { devs: vec![], seen: HashSet::new(), scanned: Instant::now(), geom, at: (0, 0), down: None, dragged: 0, pressed: false, shift: false, ctrl: false };
        i.scan();
        i
    }

    /// The grid as the backend now draws it (configure()'s).
    pub fn set_geom(&mut self, g: Geom) {
        self.geom = g;
    }

    /// The touchscreen and the keyboards, and those plugged in since.
    fn scan(&mut self) {
        use std::os::unix::fs::OpenOptionsExt;
        self.scanned = Instant::now();
        let Ok(dir) = std::fs::read_dir("/dev/input") else { return };
        for e in dir.flatten() {
            let p = e.path();
            if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("event")) || !self.seen.insert(p.clone()) {
                continue;
            }
            let Ok(f) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&p) else { continue };
            let fd = f.as_raw_fd();
            let kind = if has_bit(fd, EV_ABS as u32, ABS_MT_POSITION_X) {
                match (abs_range(fd, ABS_MT_POSITION_X), abs_range(fd, ABS_MT_POSITION_Y)) {
                    (Some(x), Some(y)) => Kind::Touch { x: (ABS_MT_POSITION_X, x), y: (ABS_MT_POSITION_Y, y) },
                    _ => continue,
                }
            } else if has_bit(fd, EV_ABS as u32, ABS_X) && has_bit(fd, EV_KEY as u32, BTN_TOUCH) {
                match (abs_range(fd, ABS_X), abs_range(fd, ABS_Y)) {
                    (Some(x), Some(y)) => Kind::Touch { x: (ABS_X, x), y: (ABS_Y, y) },
                    _ => continue,
                }
            } else if has_bit(fd, EV_KEY as u32, 30) {
                Kind::Keys // KEY_A: a keyboard (not the Home and Power buttons)
            } else {
                continue;
            };
            self.devs.push(Dev { f, kind });
        }
    }


    /// What came within the timeout: a tap a click, a drag a scroll (a row
    /// a cell's height), keys as crossterm's.
    pub fn events(&mut self, timeout: Duration) -> io::Result<Vec<Ev>> {
        if self.scanned.elapsed() > Duration::from_secs(2) {
            self.scan();
        }
        let mut fds: Vec<libc::pollfd> = self.devs.iter().map(|d| libc::pollfd { fd: d.f.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout.as_millis() as i32) };
        let mut out = vec![];
        let mut gone = vec![];
        for (i, pfd) in fds.iter().enumerate() {
            if pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                gone.push(i);
                continue;
            }
            if pfd.revents & libc::POLLIN == 0 {
                continue;
            }
            loop {
                let mut e = std::mem::MaybeUninit::<InputEvent>::uninit();
                let n = unsafe { libc::read(pfd.fd, e.as_mut_ptr() as *mut _, std::mem::size_of::<InputEvent>()) };
                if n != std::mem::size_of::<InputEvent>() as isize {
                    break;
                }
                let e = unsafe { e.assume_init() };
                self.handle(i, &e, &mut out);
            }
        }
        // (a keyboard unplugged: dropped, found again if it comes back)
        for i in gone.into_iter().rev() {
            self.devs.remove(i);
            self.seen.clear();
        }
        Ok(out)
    }

    fn handle(&mut self, dev: usize, e: &InputEvent, out: &mut Vec<Ev>) {
        match &self.devs[dev].kind {
            Kind::Touch { x, y } => {
                let g = self.geom;
                let ch = g.ch as i32;
                if e.ty == EV_ABS && e.code == x.0 {
                    self.at.0 = (e.value - x.1 .0) * g.pw as i32 / (x.1 .1 - x.1 .0 + 1);
                } else if e.ty == EV_ABS && e.code == y.0 {
                    self.at.1 = (e.value - y.1 .0) * g.ph as i32 / (y.1 .1 - y.1 .0 + 1);
                } else if (e.ty == EV_KEY && e.code == BTN_TOUCH) || (e.ty == EV_ABS && e.code == ABS_MT_TRACKING_ID) {
                    self.pressed = if e.ty == EV_KEY { e.value != 0 } else { e.value >= 0 };
                } else if e.ty == EV_SYN && e.code == 0 {
                    match (self.pressed, self.down) {
                        (true, None) => {
                            self.down = Some(self.at);
                            self.dragged = 0;
                        }
                        (true, Some(d)) => {
                            // a row each time the finger has gone a cell's height
                            // further down the grid (turned as it is)
                            let rows = (g.to_logical(self.at).1 - g.to_logical(d).1) / ch;
                            if rows != self.dragged {
                                out.push(Ev::Scroll(self.dragged - rows));
                                self.dragged = rows;
                            }
                        }
                        (false, Some(d)) => {
                            self.down = None;
                            if self.dragged == 0 && (self.at.1 - d.1).abs() < ch && (self.at.0 - d.0).abs() < ch {
                                let (cx, cy) = g.cell(d);
                                out.push(Ev::Click(cx, cy));
                            }
                        }
                        (false, None) => {}
                    }
                }
            }
            Kind::Keys => {
                if e.ty != EV_KEY {
                    return;
                }
                match e.code {
                    42 | 54 => self.shift = e.value != 0,
                    29 | 97 => self.ctrl = e.value != 0,
                    _ if e.value != 0 => {
                        if let Some(code) = keycode(e.code, self.shift) {
                            let mut m = KeyModifiers::NONE;
                            if self.ctrl {
                                m |= KeyModifiers::CONTROL;
                            }
                            if self.shift && code == KeyCode::Tab {
                                out.push(Ev::Key(KeyEvent::new(KeyCode::BackTab, m)));
                            } else {
                                out.push(Ev::Key(KeyEvent::new(code, m)));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// A US keyboard's evdev key code as crossterm's.
fn keycode(code: u16, shift: bool) -> Option<KeyCode> {
    const ROW1: &[u8] = b"1234567890-=";
    const ROW1S: &[u8] = b"!@#$%^&*()_+";
    const ROW2: &[u8] = b"qwertyuiop[]";
    const ROW2S: &[u8] = b"QWERTYUIOP{}";
    const ROW3: &[u8] = b"asdfghjkl;'`";
    const ROW3S: &[u8] = b"ASDFGHJKL:\"~";
    const ROW4: &[u8] = b"\\zxcvbnm,./";
    const ROW4S: &[u8] = b"|ZXCVBNM<>?";
    let pick = |plain: &[u8], shifted: &[u8], i: usize| Some(KeyCode::Char((if shift { shifted } else { plain })[i] as char));
    match code {
        1 => Some(KeyCode::Esc),
        2..=13 => pick(ROW1, ROW1S, code as usize - 2),
        14 => Some(KeyCode::Backspace),
        15 => Some(KeyCode::Tab),
        16..=27 => pick(ROW2, ROW2S, code as usize - 16),
        28 | 96 => Some(KeyCode::Enter),
        30..=41 => pick(ROW3, ROW3S, code as usize - 30),
        43..=53 => pick(ROW4, ROW4S, code as usize - 43),
        57 => Some(KeyCode::Char(' ')),
        59..=68 => Some(KeyCode::F(code as u8 - 58)),
        87 | 88 => Some(KeyCode::F(code as u8 - 76)),
        102 => Some(KeyCode::Home),
        103 => Some(KeyCode::Up),
        104 => Some(KeyCode::PageUp),
        105 => Some(KeyCode::Left),
        106 => Some(KeyCode::Right),
        107 => Some(KeyCode::End),
        108 => Some(KeyCode::Down),
        109 => Some(KeyCode::PageDown),
        110 => Some(KeyCode::Insert),
        111 => Some(KeyCode::Delete),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turned_grids() {
        // portrait: 768 x 1024, cells 11 x 21: 69 x 48, a margin of 4 and 8
        let g = Geom::new(768, 1024, 0, 11, 21);
        assert_eq!((g.cols, g.rows, g.origin()), (69, 48, (4, 8)));
        assert_eq!(g.cell((4, 8)), (0, 0));
        // a quarter turn clockwise: the grid 1024 wide; its top left at the
        // screen's top right, its top right at the bottom right
        let g = Geom::new(768, 1024, 1, 11, 21);
        assert_eq!((g.cols, g.rows), (93, 36));
        assert_eq!(g.cell((767, 0)), (0, 0));
        assert_eq!(g.cell((767, 1023)), (92, 0));
        assert_eq!(g.cell((0, 0)), (0, 35));
        // upside down and the other side
        assert_eq!(Geom::new(768, 1024, 2, 11, 21).cell((767, 1023)), (0, 0));
        assert_eq!(Geom::new(768, 1024, 3, 11, 21).cell((0, 1023)), (0, 0));
    }

    #[test]
    fn keys_and_shapes() {
        assert_eq!(keycode(30, false), Some(KeyCode::Char('a')));
        assert_eq!(keycode(30, true), Some(KeyCode::Char('A')));
        assert_eq!(keycode(2, true), Some(KeyCode::Char('!')));
        assert_eq!(keycode(53, false), Some(KeyCode::Char('/')));
        assert_eq!(keycode(43, true), Some(KeyCode::Char('|')));
        assert_eq!(rgb(Color::Indexed(196), [0; 3]), [255, 0, 0]);
        assert_eq!(rgb(Color::Indexed(244), [0; 3]), [128; 3]);
        let mut v = vec![];
        // a cell's border corner: two rectangles meeting at its centre
        assert!(shape(&mut v, '┌', 0, 0, 10, 20, [255; 4]));
        assert_eq!(v.len(), 8);
        assert!(v.iter().any(|p| p.x == 10) && v.iter().any(|p| p.y == 20));
        v.clear();
        // a gauge's 3/8 block: the cell's left three eighths
        assert!(shape(&mut v, '▍', 0, 0, 16, 20, [255; 4]));
        assert_eq!(v.iter().map(|p| p.x).max(), Some(6));
        assert!(!shape(&mut v, 'a', 0, 0, 10, 20, [255; 4]));
    }
}
