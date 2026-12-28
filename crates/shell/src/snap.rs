//! Taking a screenshot, and drawing on one. Each is a window of its own on a thread of its own, and both are
//! gone completely afterwards. The screen stands still while a part of it is chosen, so what is moving can be caught.
use crate::jobs::{self, keep_shot, Filming, Link, Msg};
use crate::ui::g;
use smooth_compose::{Align, Gfx, Painter, TextStyle};
use smooth_core::color::{rgb, Color, Palette};
use smooth_core::i18n::tr;
use smooth_core::snap::{Area, Canvas, Tool};
use smooth_core::{rect, Rect};
use smooth_platform::image::{self, Pixels};
use smooth_platform::util::{self, Monitor};
use smooth_platform::wins;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub enum Job {
    /// Wait this long, then choose a part of the screen. While one recording is `filming`, there is no second one.
    Take { wait: Duration, filming: bool },
    /// Draw on the picture in this file.
    Draw(String),
}

/// What came of choosing.
enum Taken {
    Picture(Pixels),
    /// Record this part of a monitor, with sound or without. The picture is a small one of how it looks now.
    Film(isize, Area, bool, Pixels),
    /// End the recording that is going on.
    Stop,
}

const CLASS: PCWSTR = w!("SmoothSnap");
/// Posted to ourselves: the window lost the keyboard, or the screens changed.
const OVER: u32 = WM_APP;
const COLOURS: [u32; 5] = [0xef4444, 0xfacc15, 0x3b82f6, 0xffffff, 0x111114];
/// Height of the bar, and the room for its shadow.
const BAR: f32 = 46.0;
const ROOM: f32 = 18.0;

/// What the bar offers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Menu {
    /// A screenshot, or a recording. If one is going on, it can be stopped here.
    First { filming: bool },
    Shot,
    Film,
    Draw,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Shot,
    Back,
    Region,
    Window,
    Full,
    Film,
    Sound,
    Stop,
    Tool(Tool),
    Colour(usize),
    Undo,
    Done,
    Close,
}
fn face(p: Press) -> (char, &'static str) {
    match p {
        Press::Shot => (g::PICTURE, tr("Screenshot")),
        Press::Back => (g::BACK, ""),
        Press::Region => (g::CROP, tr("Area")),
        Press::Window => (g::FRAME, tr("Window")),
        Press::Full => (g::FULL, tr("Full screen")),
        Press::Film => (g::RECORD, tr("Record")),
        Press::Sound => (g::VOLUME[3], tr("Sound")),
        Press::Stop => (g::STOP, tr("Stop")),
        Press::Tool(Tool::Pen) => (g::PEN, ""),
        Press::Tool(Tool::Highlighter) => (g::MARKER, ""),
        Press::Tool(Tool::Arrow) => (g::ARROW, ""),
        Press::Tool(Tool::Blur) => (g::DROP, ""),
        Press::Colour(_) => (' ', ""),
        Press::Undo => (g::UNDO, ""),
        Press::Done => (g::CHECK, ""),
        Press::Close => (g::CLOSE, ""),
    }
}

/// The bar as three pictures: at rest, everything pointed at, everything chosen. Whatever it has to show is put
/// together from those, so the thread of the window needs no fonts and no graphics device.
struct Bar {
    w: i32,
    h: i32,
    rest: Pixels,
    hover: Pixels,
    lit: Pixels,
    keys: Vec<(Press, Area)>,
}
impl Bar {
    fn new(gfx: &Gfx, c: &Palette, scale: f32, menu: Menu) -> Result<Bar> {
        let list: Vec<Press> = match menu {
            Menu::First { filming } => vec![Press::Shot, if filming { Press::Stop } else { Press::Film }, Press::Close],
            Menu::Shot => vec![Press::Back, Press::Region, Press::Window, Press::Full, Press::Close],
            Menu::Film => vec![Press::Back, Press::Region, Press::Window, Press::Full, Press::Sound, Press::Close],
            Menu::Draw => {
                let tools = [Tool::Pen, Tool::Highlighter, Tool::Arrow, Tool::Blur].map(Press::Tool);
                tools.into_iter().chain((0..COLOURS.len()).map(Press::Colour)).chain([Press::Undo, Press::Close, Press::Done]).collect()
            }
        };
        let mut x = ROOM + 6.0;
        let cells: Vec<(Press, Rect)> = list
            .into_iter()
            .map(|p| {
                let label = face(p).1;
                let w = match p {
                    Press::Colour(_) => 28.0,
                    _ if label.is_empty() => 36.0,
                    _ => gfx.shared.measure(label, 13.0, 600, None).0.ceil() + 46.0,
                };
                // A little air between groups.
                if matches!(p, Press::Colour(0) | Press::Undo | Press::Sound) {
                    x += 8.0;
                }
                let r = rect(x, ROOM + (BAR - 34.0) / 2.0, w, 34.0);
                x += w + 2.0;
                (p, r)
            })
            .collect();
        let size = (x + 4.0 + ROOM, BAR + 2.0 * ROOM);
        let (w, h) = ((size.0 * scale).ceil() as u32, (size.1 * scale).ceil() as u32);
        let paint = |back: bool, fill: Color, ink: Color| -> Result<Pixels> {
            let bgra = gfx.offscreen(w, h, scale, |p| {
                if back {
                    let a = rect(ROOM, ROOM, size.0 - 2.0 * ROOM, BAR);
                    for i in (1..=9).rev() {
                        let q = i as f32 * 1.7;
                        p.fill(rect(a.x - q, a.y - q + 3.0, a.w + 2.0 * q, a.h + 2.0 * q), BAR / 2.0 + q, Color::BLACK.alpha(0.025));
                    }
                    p.fill(a, BAR / 2.0, c.solid);
                    p.stroke(a, BAR / 2.0, 1.0, c.rim);
                }
                for (key, r) in &cells {
                    cell(p, *key, *r, fill, ink, if fill == c.accent { c.text } else { c.line });
                }
            })?;
            Ok(Pixels { w, h, bgra })
        };
        let px = |v: f32| (v * scale).round() as i32;
        Ok(Bar {
            w: w as i32,
            h: h as i32,
            rest: paint(true, Color::BLACK.alpha(0.0), c.dim)?,
            hover: paint(false, c.glow, c.text)?,
            lit: paint(false, c.accent, c.on_accent)?,
            keys: cells.iter().map(|(k, r)| (*k, Area::new(px(r.x), px(r.y), px(r.right()), px(r.bottom())))).collect(),
        })
    }
}
fn cell(p: &mut Painter, key: Press, r: Rect, fill: Color, ink: Color, ring: Color) {
    if let Press::Colour(i) = key {
        p.fill(r.center(26.0, 26.0), 13.0, fill);
        p.fill(r.center(18.0, 18.0), 9.0, rgb(COLOURS[i]));
        return p.stroke(r.center(20.0, 20.0), 10.0, 1.0, ring);
    }
    let (glyph, label) = face(key);
    p.fill(r, 17.0, fill);
    if label.is_empty() {
        return p.icon(glyph, r, 15.0, ink);
    }
    p.icon(glyph, rect(r.x + 12.0, r.y, 16.0, r.h), 14.0, ink);
    p.text(label, rect(r.x + 34.0, r.y, r.w - 40.0, r.h), TextStyle { size: 13.0, weight: 600, align: Align::Left, color: ink, wrap: false });
}

/// What the bars look like, for `smooth --render`.
pub fn picture(gfx: &Gfx, c: &Palette, scale: f32, menu: Menu) -> Result<Pixels> {
    let b = Bar::new(gfx, c, scale, menu)?;
    let d = Dib::new(b.w, b.h).ok_or(Error::from(E_FAIL))?;
    d.fill(d.all(), rgb(0x5a6a8a));
    d.blend(&Dib::of(&b.rest).ok_or(Error::from(E_FAIL))?, (0, 0), d.all());
    let looks = match menu {
        Menu::First { .. } => vec![(0, &b.hover)],
        Menu::Shot | Menu::Film => vec![(1, &b.lit), (2, &b.hover)],
        Menu::Draw => vec![(0, &b.lit), (1, &b.hover), (5, &b.lit)],
    };
    for (n, from) in looks {
        if let (Some((_, a)), Some(from)) = (b.keys.get(n), Dib::of(from)) {
            d.blend(&from, (0, 0), *a);
        }
    }
    Ok(d.crop(d.all()))
}

/// What the box around an area looks like, for `smooth --render`.
pub fn box_picture(c: &Palette, scale: f32) -> Result<Pixels> {
    let gone = || Error::from(E_FAIL);
    let px = |v: f32| (v * scale) as i32;
    let (bright, d) = (Dib::new(px(360.0), px(220.0)).ok_or_else(gone)?, Dib::new(px(360.0), px(220.0)).ok_or_else(gone)?);
    bright.fill(bright.all(), rgb(0x8ea0c4));
    d.fill(d.all(), rgb(0x4e586b));
    Line::new(c.accent, scale).ok_or_else(gone)?.window(&d, &bright, d.all().grow(-px(30.0)));
    Ok(d.crop(d.all()))
}

static BUSY: AtomicBool = AtomicBool::new(false);
/// Whether a recording gets what the computer plays; as it was the last time.
static SOUND: AtomicBool = AtomicBool::new(false);

/// Begin, on a thread of its own. Does nothing while another one is open.
pub fn start(gfx: &Gfx, c: &Palette, link: &Link, job: Job) {
    if BUSY.swap(true, SeqCst) {
        return;
    }
    let (x, y) = util::cursor();
    let here = util::monitor_at(x, y);
    let monitors = util::monitors();
    let (Some(m), link, solid, accent) = (monitors.into_iter().find(|m| m.id == here), link.clone(), c.solid, c.accent) else {
        return BUSY.store(false, SeqCst);
    };
    let menus = match job {
        Job::Take { filming, .. } => vec![Menu::First { filming }, Menu::Shot, Menu::Film],
        Job::Draw(_) => vec![Menu::Draw],
    };
    let Ok(bars) = menus.into_iter().map(|n| Bar::new(gfx, c, m.scale, n)).collect::<Result<Vec<_>>>() else {
        link.send(Msg::Shot(None));
        return BUSY.store(false, SeqCst);
    };
    util::thread("snap", move || {
        let before = wins::foreground();
        let done = match job {
            Job::Take { wait, .. } => {
                std::thread::sleep(wait);
                take(&bars, &m, accent)
            }
            Job::Draw(path) => draw(&bars[0], &m, solid, &path).map(|p| p.map(Taken::Picture)),
        };
        // A recording goes on right here, and should have nothing of this with it.
        drop(bars);
        // The window is gone; the next one may come while this one is still being saved.
        BUSY.store(false, SeqCst);
        if before != 0 && done.is_ok() {
            util::foreground(util::hwnd(before));
        }
        match done {
            Ok(Some(Taken::Picture(p))) => keep_shot(&link, &p),
            Ok(Some(Taken::Film(monitor, area, sound, face))) => jobs::film(&link, monitor, area, sound, face),
            Ok(Some(Taken::Stop)) => link.send(Msg::Film(Filming::Stop)),
            Ok(None) => {}
            Err(_) => link.send(Msg::Shot(None)),
        }
    });
}

// Pixels that Windows can draw with.

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}
impl Dib {
    fn new(w: i32, h: i32) -> Option<Dib> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits: *mut c_void = std::ptr::null_mut();
            match CreateDIBSection(None, &info(w, h), DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) if !bits.is_null() => Some(Dib { dc, bitmap, old: SelectObject(dc, bitmap.into()), bits: bits as _, w, h }),
                _ => {
                    let _ = DeleteDC(dc);
                    None
                }
            }
        }
    }
    fn of(p: &Pixels) -> Option<Dib> {
        let mut d = Dib::new(p.w as i32, p.h as i32)?;
        d.bytes().copy_from_slice(&p.bgra);
        Some(d)
    }
    fn all(&self) -> Area {
        Area::new(0, 0, self.w, self.h)
    }
    fn bytes(&mut self) -> &mut [u8] {
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, self.w as usize * self.h as usize * 4)
        }
    }
    fn copy(&self, from: &Dib, a: Area) {
        unsafe {
            let _ = BitBlt(self.dc, a.l, a.t, a.w(), a.h(), Some(from.dc), a.l, a.t, SRCCOPY);
        }
    }
    /// The part `a` of a picture that lies at `at`.
    fn blend(&self, from: &Dib, at: (i32, i32), a: Area) {
        let how = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        let a = a.and(from.all());
        unsafe {
            let _ = AlphaBlend(self.dc, at.0 + a.l, at.1 + a.t, a.w(), a.h(), from.dc, a.l, a.t, a.w(), a.h(), how);
        }
    }
    fn fill(&self, a: Area, c: Color) {
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0) as u32;
        unsafe {
            let b = CreateSolidBrush(COLORREF(byte(c.r) | byte(c.g) << 8 | byte(c.b) << 16));
            FillRect(self.dc, &RECT { left: a.l, top: a.t, right: a.r, bottom: a.b }, b);
            let _ = DeleteObject(b.into());
        }
    }
    fn crop(&self, a: Area) -> Pixels {
        let a = a.and(self.all());
        let mut bgra = Vec::with_capacity((a.w() * a.h() * 4) as usize);
        unsafe {
            let _ = GdiFlush();
            for y in a.t..a.b {
                let row = self.bits.add((y as usize * self.w as usize + a.l as usize) * 4);
                bgra.extend_from_slice(std::slice::from_raw_parts(row, a.w() as usize * 4));
            }
        }
        // The screen has no transparency, and GDI leaves that byte empty.
        bgra.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p[3] = 255);
        Pixels { w: a.w() as u32, h: a.h() as u32, bgra }
    }
}
impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}
fn info(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() }
}

/// The bar where it is shown, and what the pointer does with it.
struct Shown<'a> {
    bar: &'a Bar,
    looks: [Dib; 3],
    at: (i32, i32),
    over: Option<Press>,
    down: Option<Press>,
}
impl<'a> Shown<'a> {
    fn new(bar: &'a Bar, at: (i32, i32)) -> Option<Self> {
        Some(Self { bar, looks: [Dib::of(&bar.rest)?, Dib::of(&bar.hover)?, Dib::of(&bar.lit)?], at, over: None, down: None })
    }
    fn area(&self) -> Area {
        Area::new(self.at.0, self.at.1, self.at.0 + self.bar.w, self.at.1 + self.bar.h)
    }
    /// Is the pointer on it, whatever is there?
    fn has(&self, p: (i32, i32), scale: f32) -> bool {
        self.area().grow(-(ROOM * scale) as i32).has(p)
    }
    fn key(&self, p: (i32, i32)) -> Option<Press> {
        self.bar.keys.iter().find(|k| k.1.has((p.0 - self.at.0, p.1 - self.at.1))).map(|k| k.0)
    }
    fn paint(&self, to: &Dib, lit: impl Fn(Press) -> bool) {
        let [rest, hover, chosen] = &self.looks;
        to.blend(rest, self.at, rest.all());
        for (k, a) in &self.bar.keys {
            if lit(*k) {
                to.blend(chosen, self.at, *a);
            } else if self.over == Some(*k) {
                to.blend(hover, self.at, *a);
            }
        }
    }
}

// The window. Its messages are read where they arrive, in the loops below; only what is sent comes by here.

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_CLOSE | WM_DISPLAYCHANGE => _ = PostMessageW(Some(h), OVER, WPARAM(1), LPARAM(0)),
            WM_ACTIVATE if w.0 & 0xffff == WA_INACTIVE as usize => _ = PostMessageW(Some(h), OVER, WPARAM(0), LPARAM(0)),
            WM_ERASEBKGND => return LRESULT(1),
            _ => return DefWindowProcW(h, m, w, l),
        }
        LRESULT(0)
    }
}
struct Window(HWND);
impl Window {
    fn new(style: WINDOW_EX_STYLE, x: i32, y: i32, w: i32, h: i32) -> Result<Window> {
        unsafe {
            let hi = GetModuleHandleW(None)?;
            // The second time it is there already.
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hi.into(), lpszClassName: CLASS, ..Default::default() });
            let win = CreateWindowExW(style, CLASS, &HSTRING::from(tr("Screenshot")), WS_POPUP, x, y, w, h, None, None, Some(hi.into()), None)?;
            // It should be there at once, and Windows should not take it for a program in full screen.
            let on = BOOL(1);
            let _ = DwmSetWindowAttribute(win, DWMWA_TRANSITIONS_FORCEDISABLED, &on as *const _ as _, 4);
            let _ = SetPropW(win, w!("NonRudeHWND"), Some(HANDLE(1 as _)));
            Ok(Window(win))
        }
    }
    fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.0, SW_SHOW);
        }
        util::foreground(self.0);
    }
    fn again(&self, a: Area) {
        if !a.is_empty() {
            unsafe {
                let _ = InvalidateRect(Some(self.0), Some(&RECT { left: a.l, top: a.t, right: a.r, bottom: a.b }), false);
            }
        }
    }
    /// Put what `compose` makes of the part that is out of date on the screen.
    fn paint(&self, back: &Dib, compose: impl FnOnce(Area)) {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(self.0, &mut ps);
            let r = ps.rcPaint;
            SelectClipRgn(back.dc, None);
            IntersectClipRect(back.dc, r.left, r.top, r.right, r.bottom);
            compose(Area::new(r.left, r.top, r.right, r.bottom));
            let _ = BitBlt(dc, r.left, r.top, r.right - r.left, r.bottom - r.top, Some(back.dc), r.left, r.top, SRCCOPY);
            let _ = EndPaint(self.0, &ps);
        }
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
fn cursor(name: PCWSTR) {
    unsafe {
        if let Ok(c) = LoadCursorW(None, name) {
            SetCursor(Some(c));
        }
    }
}
fn point(l: LPARAM) -> (i32, i32) {
    ((l.0 & 0xffff) as i16 as i32, (l.0 >> 16 & 0xffff) as i16 as i32)
}
fn next(m: &mut MSG) -> bool {
    unsafe { GetMessageW(m, None, 0, 0).0 > 0 }
}

/// A fine line with round corners. GDI only knows jagged ones, so all four are cut from a small picture of a ring.
struct Line {
    ring: Dib,
    round: i32,
    thick: i32,
    colour: Color,
}
impl Line {
    fn new(colour: Color, scale: f32) -> Option<Line> {
        let (round, thick) = ((9.0 * scale).round() as i32, (1.5 * scale).round() as i32);
        let mut ring = Dib::new(2 * round, 2 * round)?;
        for (i, p) in ring.bytes().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let at = |v: i32| (v - round) as f32 + 0.5;
            let d = at(i as i32 % (2 * round)).hypot(at(i as i32 / (2 * round)));
            let a = (round as f32 - d + 0.5).clamp(0.0, 1.0) * (d - (round - thick) as f32 + 0.5).clamp(0.0, 1.0);
            *p = [colour.b, colour.g, colour.r, 1.0].map(|v| (v * a * 255.0).round() as u8);
        }
        Some(Line { ring, round, thick, colour })
    }
    /// What is too small for round corners has none.
    fn corner(&self, a: Area) -> i32 {
        if a.w().min(a.h()) < 2 * self.round { 0 } else { self.round }
    }
    /// Along the inside of `a`.
    fn draw(&self, to: &Dib, a: Area) {
        let (q, t, far) = (self.corner(a), self.thick, 2 * self.round);
        for e in [Area::new(a.l + q, a.t, a.r - q, a.t + t), Area::new(a.l + q, a.b - t, a.r - q, a.b), Area::new(a.l, a.t + q, a.l + t, a.b - q), Area::new(a.r - t, a.t + q, a.r, a.b - q)] {
            to.fill(e, self.colour);
        }
        if q > 0 {
            for (at, (x, y)) in [((a.l, a.t), (0, 0)), ((a.r - far, a.t), (q, 0)), ((a.l, a.b - far), (0, q)), ((a.r - far, a.b - far), (q, q))] {
                to.blend(&self.ring, at, Area::new(x, y, x + q, y + q));
            }
        }
    }
    /// Show this part of a picture within the line.
    fn window(&self, to: &Dib, from: &Dib, a: Area) {
        let q = self.corner(a);
        unsafe {
            let was = SaveDC(to.dc);
            let round = CreateRoundRectRgn(a.l, a.t, a.r + 1, a.b + 1, 2 * q, 2 * q);
            ExtSelectClipRgn(to.dc, Some(round), RGN_AND);
            let _ = DeleteObject(round.into());
            to.copy(from, a.and(to.all()));
            let _ = RestoreDC(to.dc, was);
        }
        self.draw(to, a);
    }
}

/// A line around what is being recorded. It is not in the film, and clicks go through it. Nothing ever moves in it, so it
/// costs nothing. It belongs to the thread that reads the messages of the shell.
pub struct Frame(HWND);
impl Frame {
    pub fn new(a: Area, colour: Color) -> Option<Frame> {
        const NAME: PCWSTR = w!("SmoothFrame");
        unsafe extern "system" fn plain(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let here = util::monitor_at(a.l, a.t);
        let line = Line::new(colour, util::monitors().iter().find(|m| m.id == here).map_or(1.0, |m| m.scale))?;
        let o = a.grow(line.thick);
        let mut p = Dib::new(o.w(), o.h())?;
        line.draw(&p, p.all());
        // What GDI filled has no alpha yet.
        p.bytes().as_chunks_mut::<4>().0.iter_mut().filter(|q| q[3] == 0 && **q != [0; 4]).for_each(|q| q[3] = 255);
        unsafe {
            let hi = GetModuleHandleW(None).ok()?;
            // The second time it is there already.
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(plain), hInstance: hi.into(), lpszClassName: NAME, ..Default::default() });
            let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
            let f = Frame(CreateWindowExW(style, NAME, None, WS_POPUP, o.l, o.t, o.w(), o.h(), None, None, Some(hi.into()), None).ok()?);
            // Rather none at all than one in the film.
            SetWindowDisplayAffinity(f.0, WDA_EXCLUDEFROMCAPTURE).ok()?;
            let (size, how) = (SIZE { cx: o.w(), cy: o.h() }, BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() });
            UpdateLayeredWindow(f.0, None, None, Some(&size), Some(p.dc), Some(&POINT::default()), COLORREF(0), Some(&how), ULW_ALPHA).ok()?;
            let _ = ShowWindow(f.0, SW_SHOWNOACTIVATE);
            Some(f)
        }
    }
}
impl Drop for Frame {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// Let the user choose a part of the screen. `None` if they changed their mind. The first bar asks what it is for, the
/// others are for a screenshot and for a recording. Whoever drags at once wants a screenshot.
fn take(bars: &[Bar], m: &Monitor, accent: Color) -> Result<Option<Taken>> {
    let [x0, y0, w, h] = [SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN].map(|i| unsafe { GetSystemMetrics(i) });
    let here = |a: Area| Area::new(a.l - x0, a.t - y0, a.r - x0, a.b - y0).and(Area::new(0, 0, w, h));
    let gone = || Error::from(E_OUTOFMEMORY);
    let (screen, mut dim, back) = (Dib::new(w, h).ok_or_else(gone)?, Dib::new(w, h).ok_or_else(gone)?, Dib::new(w, h).ok_or_else(gone)?);
    unsafe {
        let dc = GetDC(None);
        let got = BitBlt(screen.dc, 0, 0, w, h, Some(dc), x0, y0, SRCCOPY | CAPTUREBLT);
        ReleaseDC(None, dc);
        got?;
    }
    dim.copy(&screen, dim.all());
    dim.bytes().iter_mut().for_each(|v| *v = (*v as u32 * 140 / 256) as u8);
    let windows: Vec<Area> = wins::frames().into_iter().map(here).filter(|a| !a.is_empty()).collect();
    let monitors = util::monitors();
    let screens: Vec<Area> = monitors.iter().map(|m| here(Area::new(m.x, m.y, m.x + m.w, m.y + m.h))).collect();
    let under = |p: (i32, i32)| windows.iter().find(|a| a.has(p)).copied();
    let screen_at = |p: (i32, i32)| screens.iter().find(|a| a.has(p)).copied();
    let mine = here(Area::new(m.x, m.y, m.x + m.w, m.y + m.h));
    let show = |i: usize| Shown::new(&bars[i], (mine.l + (mine.w() - bars[i].w) / 2, mine.t + (20.0 * m.scale) as i32));
    let mut shown = show(0).ok_or_else(gone)?;
    let line = Line::new(accent, m.scale).ok_or_else(gone)?;

    let win = Window::new(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, x0, y0, w, h)?;
    let (px, py) = util::cursor();
    let mut at = (px - x0, py - y0);
    let (mut only_windows, mut film) = (false, false);
    let done = |a: Area, film: bool| {
        if !film {
            return Some(Taken::Picture(screen.crop(a)));
        }
        // The monitor that has the most of it.
        let (m, all) = monitors.iter().zip(&screens).max_by_key(|(_, s)| a.and(**s).w() as i64 * a.and(**s).h() as i64)?;
        let part = Area::new(a.l - all.l, a.t - all.t, a.r - all.l, a.b - all.t).film(all.w(), all.h());
        let p = screen.crop(Area::new(part.l + all.l, part.t + all.t, part.r + all.l, part.b + all.t));
        let k = (jobs::BIG as f32 / p.w.max(p.h) as f32).min(1.0);
        Some(Taken::Film(m.id, part, SOUND.load(SeqCst), p.shrink((p.w as f32 * k) as u32, (p.h as f32 * k) as u32)))
    };
    let mut from: Option<(i32, i32)> = None;
    let mut chosen = under(at);
    win.show();
    cursor(IDC_CROSS);

    let mut msg = MSG::default();
    while next(&mut msg) {
        let was = (chosen, shown.over, from.is_some());
        match msg.message {
            WM_PAINT => {
                win.paint(&back, |a| {
                    back.copy(&dim, a);
                    if let Some(c) = chosen {
                        line.window(&back, &screen, c);
                    }
                    if from.is_none() {
                        shown.paint(&back, |k| match k {
                            Press::Region => !only_windows,
                            Press::Window => only_windows,
                            Press::Sound => SOUND.load(SeqCst),
                            _ => false,
                        });
                    }
                });
                continue;
            }
            WM_MOUSEMOVE => {
                at = point(msg.lParam);
                let on_bar = from.is_none() && shown.has(at, m.scale);
                shown.over = if on_bar { shown.key(at) } else { None };
                chosen = match from {
                    Some(f) if !only_windows => Area::dragged(f, at).map(|a| a.and(back.all())).or_else(|| under(f)),
                    _ if on_bar => None,
                    _ => under(at),
                };
                cursor(if on_bar { IDC_ARROW } else { IDC_CROSS });
            }
            WM_LBUTTONDOWN => {
                at = point(msg.lParam);
                if shown.has(at, m.scale) {
                    shown.down = shown.key(at);
                } else {
                    from = Some(at);
                    unsafe { SetCapture(win.0) };
                }
            }
            WM_LBUTTONUP => {
                at = point(msg.lParam);
                if let Some(f) = from.take() {
                    unsafe { _ = ReleaseCapture() };
                    let dragged = Area::dragged(f, at).filter(|_| !only_windows).map(|a| a.and(back.all()));
                    if let Some(a) = dragged.or_else(|| under(at)).filter(|a| !a.is_empty()) {
                        return Ok(done(a, film));
                    }
                    chosen = None;
                } else if let Some(k) = shown.down.take().filter(|k| shown.key(at) == Some(*k)) {
                    let old = shown.area();
                    match k {
                        Press::Shot | Press::Film | Press::Back => {
                            film = k == Press::Film;
                            only_windows = false;
                            shown = show([Press::Back, Press::Shot, Press::Film].iter().position(|x| *x == k).unwrap_or(0)).ok_or_else(gone)?;
                            shown.over = shown.key(at);
                        }
                        Press::Full => return Ok(done(mine, film)),
                        Press::Stop => return Ok(Some(Taken::Stop)),
                        Press::Sound => _ = SOUND.fetch_xor(true, SeqCst),
                        k => only_windows = k == Press::Window,
                    }
                    win.again(old.with(shown.area()));
                }
            }
            // On release, or whatever is below would get that and open a menu.
            WM_RBUTTONUP => return Ok(None),
            WM_KEYDOWN => match VIRTUAL_KEY(msg.wParam.0 as u16) {
                VK_ESCAPE => return Ok(None),
                VK_RETURN => return Ok(screen_at(at).and_then(|a| done(a, film))),
                _ => {}
            },
            OVER => return Ok(None),
            _ => unsafe {
                DispatchMessageW(&msg);
            },
        }
        if was.0 != chosen {
            win.again(was.0.unwrap_or_default().with(chosen.unwrap_or_default()).and(back.all()));
        }
        if (was.1, was.2) != (shown.over, from.is_some()) {
            win.again(shown.area());
        }
    }
    Ok(None)
}

/// Let the user draw on a picture. `None` if nothing should come of it.
fn draw(bar: &Bar, m: &Monitor, ground: Color, path: &str) -> Result<Option<Pixels>> {
    let mut p = image::load(path, 0)?;
    // What is transparent lies on white.
    for q in p.bgra.as_chunks_mut::<4>().0 {
        let rest = 255 - q[3];
        *q = [q[0].saturating_add(rest), q[1].saturating_add(rest), q[2].saturating_add(rest), 255];
    }
    let mut canvas = Canvas::new(p.w, p.h, p.bgra);
    let gone = || Error::from(E_OUTOFMEMORY);
    let back = Dib::new(m.w, m.h).ok_or_else(gone)?;
    let margin = 28.0 * m.scale;
    let room = (m.w as f32 - 2.0 * margin, m.h as f32 - bar.h as f32 - 2.0 * margin);
    let k = (room.0 / canvas.w as f32).min(room.1 / canvas.h as f32).min(1.0);
    let (w, h) = ((canvas.w as f32 * k) as i32, (canvas.h as f32 * k) as i32);
    let (x, y) = ((m.w - w) / 2, (margin + (room.1 - h as f32) / 2.0) as i32);
    let picture = Area::new(x, y, x + w.max(1), y + h.max(1));
    let mut shown = Shown::new(bar, ((m.w - bar.w) / 2, m.h - bar.h - (margin * 0.6) as i32)).ok_or_else(gone)?;
    let inside = |at: (i32, i32)| ((at.0 - x) as f32 / k, (at.1 - y) as f32 / k);
    let outside = |a: Area| Area::new((a.l as f32 * k) as i32 + x, (a.t as f32 * k) as i32 + y, (a.r as f32 * k) as i32 + x, (a.b as f32 * k) as i32 + y).grow(2);

    // An ordinary window: one can go and look something up in between.
    let win = Window::new(WS_EX_APPWINDOW, m.x, m.y, m.w, m.h)?;
    win.show();
    let (mut tool, mut colour, mut drawing) = (Tool::Pen, 0, false);
    let mut msg = MSG::default();
    while next(&mut msg) {
        let mut act = None;
        match msg.message {
            WM_PAINT => win.paint(&back, |a| {
                back.fill(a, ground);
                unsafe {
                    SetStretchBltMode(back.dc, HALFTONE);
                    let _ = SetBrushOrgEx(back.dc, 0, 0, None);
                    let i = info(canvas.w, canvas.h);
                    StretchDIBits(back.dc, picture.l, picture.t, picture.w(), picture.h(), 0, 0, canvas.w, canvas.h, Some(canvas.now.as_ptr() as _), &i, DIB_RGB_COLORS, SRCCOPY);
                }
                shown.paint(&back, |k| k == Press::Tool(tool) || k == Press::Colour(colour));
            }),
            WM_MOUSEMOVE => {
                let at = point(msg.lParam);
                if drawing {
                    win.again(outside(canvas.extend(inside(at))));
                    continue;
                }
                let over = shown.key(at);
                if over != shown.over {
                    shown.over = over;
                    win.again(shown.area());
                }
                cursor(if picture.has(at) && !shown.has(at, m.scale) { IDC_CROSS } else { IDC_ARROW });
            }
            WM_LBUTTONDOWN => {
                let at = point(msg.lParam);
                if shown.has(at, m.scale) {
                    shown.down = shown.key(at);
                } else if picture.has(at) {
                    let [r, g, b] = [16, 8, 0].map(|s| (COLOURS[colour] >> s) as u8);
                    let width = if tool == Tool::Highlighter { 20.0 } else { 4.0 } * m.scale / k;
                    drawing = true;
                    unsafe { SetCapture(win.0) };
                    win.again(outside(canvas.begin(tool, [b, g, r], width, inside(at))));
                }
            }
            WM_LBUTTONUP => {
                if std::mem::take(&mut drawing) {
                    unsafe { _ = ReleaseCapture() };
                    canvas.finish();
                } else {
                    act = shown.down.take().filter(|k| shown.key(point(msg.lParam)) == Some(*k));
                }
            }
            WM_KEYDOWN => {
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                act = match VIRTUAL_KEY(msg.wParam.0 as u16) {
                    VK_ESCAPE => Some(Press::Close),
                    VK_RETURN => Some(Press::Done),
                    VK_S | VK_C if ctrl => Some(Press::Done),
                    VK_Z if ctrl => Some(Press::Undo),
                    _ => None,
                }
            }
            // Only when it is told to close, not when another window is in front for a while.
            OVER if msg.wParam.0 == 1 => return Ok(None),
            _ => unsafe {
                DispatchMessageW(&msg);
            },
        }
        match act {
            None => continue,
            Some(Press::Tool(t)) => tool = t,
            Some(Press::Colour(c)) => colour = c,
            Some(Press::Undo) => {
                if std::mem::take(&mut drawing) {
                    unsafe { _ = ReleaseCapture() };
                }
                win.again(outside(canvas.undo()));
            }
            Some(Press::Done) => {
                canvas.finish();
                return Ok(canvas.changed().then(|| Pixels { w: canvas.w as u32, h: canvas.h as u32, bgra: std::mem::take(&mut canvas.now) }));
            }
            Some(_) => return Ok(None),
        }
        win.again(shown.area());
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::WinRT::*;

    /// `cargo test -p smooth-shell live -- --ignored --test-threads 1` shows both windows for a moment and works them
    /// with messages of its own. The pointer, the clipboard and the pictures of the user are left alone.
    fn live<T>(job: impl FnOnce(&[Bar], &Monitor) -> Result<T>, script: impl FnOnce(&[Bar], &Monitor) -> Vec<(u32, usize, (i32, i32))>) -> T {
        let queue = DispatcherQueueOptions { dwSize: size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA };
        let _queue = unsafe {
            // The shell has one thread for this that stays. Here they come and go, and what is kept for the next must not go with them.
            let _ = windows::Win32::System::Com::CoIncrementMTAUsage();
            let _ = RoInitialize(RO_INIT_SINGLETHREADED);
            CreateDispatcherQueueController(queue).unwrap()
        };
        let gfx = Gfx::new().unwrap();
        let m = util::monitors().remove(0);
        let bars = [Menu::First { filming: false }, Menu::Shot, Menu::Film].map(|n| Bar::new(&gfx, &Palette::new(true, rgb(0x3b82f6), 0.6), m.scale, n).unwrap());
        let script = script(&bars, &m);
        std::thread::spawn(move || unsafe {
            let h = (0..300).find_map(|_| {
                std::thread::sleep(Duration::from_millis(10));
                FindWindowW(CLASS, None).ok().filter(|h| IsWindowVisible(*h).as_bool())
            });
            for (msg, key, (x, y)) in script {
                std::thread::sleep(Duration::from_millis(60));
                let _ = PostMessageW(h, msg, WPARAM(key), LPARAM((y << 16 | x & 0xffff) as isize));
            }
        });
        job(&bars, &m).unwrap()
    }

    #[test]
    #[ignore = "covers the screen for a moment"]
    fn live_area() {
        let p = live(|b, m| take(b, m, rgb(0x3b82f6)), |_, _| vec![(WM_LBUTTONDOWN, 0, (300, 300)), (WM_MOUSEMOVE, 0, (400, 380)), (WM_LBUTTONUP, 0, (620, 480))]);
        let Some(Taken::Picture(p)) = p else { panic!("no picture") };
        assert_eq!((p.w, p.h), (320, 180));
        assert!(p.bgra.iter().skip(3).step_by(4).all(|a| *a == 255));
    }
    #[test]
    #[ignore = "shows a frame for a moment"]
    fn live_frame() {
        let a = Area::new(300, 300, 620, 480);
        let lit = |x, y| unsafe {
            _ = DwmFlush();
            _ = DwmFlush();
            let dc = GetDC(None);
            let c = GetPixel(dc, x, y);
            ReleaseDC(None, dc);
            c.0 == 0xf6823b
        };
        let f = Frame::new(a, rgb(0x3b82f6)).unwrap();
        assert!(!lit(299, 400), "it can be seen in a recording");
        unsafe { SetWindowDisplayAffinity(f.0, WDA_NONE).unwrap() };
        assert!(lit(299, 400) && lit(620, 400) && lit(450, 299) && lit(450, 480), "it cannot be seen on the screen");
        assert!(!lit(301, 400) && !lit(618, 478), "it covers what is recorded");
        drop(f);
        assert!(!lit(299, 400), "it stays");
    }
    #[test]
    #[ignore = "covers the screen for a moment"]
    fn live_menus() {
        let click = |b: &Bar, m: &Monitor, k: Press| {
            let r = b.keys.iter().find(|x| x.0 == k).unwrap().1;
            let at = ((m.w - b.w) / 2 + r.l + 9, (20.0 * m.scale) as i32 + r.t + 9);
            [(WM_LBUTTONDOWN, 0, at), (WM_LBUTTONUP, 0, at)]
        };
        let drag = [(WM_LBUTTONDOWN, 0, (300, 300)), (WM_MOUSEMOVE, 0, (400, 380)), (WM_LBUTTONUP, 0, (621, 481))];
        let film = live(|b, m| take(b, m, rgb(0x3b82f6)), |b, m| [&click(&b[0], m, Press::Film)[..], &drag].concat());
        assert!(matches!(film, Some(Taken::Film(_, a, _, _)) if a == Area::new(300, 300, 620, 480)));
        // There and back again, and then a screenshot.
        let shot = live(|b, m| take(b, m, rgb(0x3b82f6)), |b, m| {
            [&click(&b[0], m, Press::Film)[..], &click(&b[2], m, Press::Back), &click(&b[0], m, Press::Shot), &click(&b[1], m, Press::Full)].concat()
        });
        assert!(matches!(shot, Some(Taken::Picture(p)) if p.w as i32 == util::monitors()[0].w));
    }
    #[test]
    #[ignore = "covers the screen for a moment"]
    fn live_escape() {
        assert!(live(|b, m| take(b, m, rgb(0x3b82f6)), |_, _| vec![(WM_KEYDOWN, VK_ESCAPE.0 as usize, (0, 0))]).is_none());
    }
    #[test]
    #[ignore = "covers the screen for a moment"]
    fn live_drawing() {
        let _ = unsafe { RoInitialize(RO_INIT_SINGLETHREADED) };
        let path = std::env::temp_dir().join(format!("smooth-snap-{}.png", std::process::id()));
        image::save_png(&path, &Pixels { w: 400, h: 300, bgra: vec![255; 400 * 300 * 4] }).unwrap();
        let m = util::monitors().remove(0);
        let (cx, cy) = (m.w / 2, m.h / 2 - 60);
        let script = vec![(WM_LBUTTONDOWN, 0, (cx - 50, cy)), (WM_MOUSEMOVE, 0, (cx + 50, cy)), (WM_LBUTTONUP, 0, (cx + 50, cy)), (WM_KEYDOWN, VK_RETURN.0 as usize, (0, 0))];
        let file = path.to_string_lossy().into_owned();
        let p = live(|b, m| draw(&b[0], m, rgb(0x101014), &file), |_, _| script).unwrap();
        let _ = std::fs::remove_file(path);
        assert_eq!((p.w, p.h), (400, 300));
        assert!(p.bgra.as_chunks::<4>().0.iter().filter(|q| q[..3] == [0x44, 0x44, 0xef]).count() > 100);
    }
}
