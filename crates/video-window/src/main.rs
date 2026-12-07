//! `teams-redir-video`: shows the video of a Teams call in ordinary windows, one per video element.
//!
//! The add-in starts this program and writes `videoipc` messages to its standard input; the
//! program exits when that closes. It exists as its own process because a FreeRDP plugin has no
//! window of its own to draw in, and because a graphics stack in the RDP client's address space is
//! a risk that is not needed. It draws with SDL3 (the toolkit FreeRDP's SDL client uses), so it
//! works on Wayland and on X11, scales on the GPU where there is one, and shows up under the
//! application id `teams-redir-video`, which a window rule can match to place the windows.
//!
//! Teams opens and closes video elements often (a participant starts or stops, the layout changes),
//! and every window that appears or goes makes a tiling desktop rearrange. So a window opens only
//! once its picture has been coming for `TEAMS_REDIR_VIDEO_OPEN_DELAY_MS` (default 700), and a
//! window whose element closed stays for `TEAMS_REDIR_VIDEO_KEEP_MS` (default 5000) so that the
//! next element can take it over instead of a new window opening.
//!
//! `TEAMS_REDIR_VIDEO_LAYOUT=tiled` puts every camera picture side by side in one window instead,
//! "Teams call video", laid out as a grid that fits the window. A shared screen still gets a window
//! of its own. In that window, too, a picture's place stays for `TEAMS_REDIR_VIDEO_KEEP_MS` after
//! its element closed, for the next element to take over, so the grid does not reshuffle each time
//! Teams swaps elements.
//!
//! `TEAMS_REDIR_VIDEO_CHECK=1` makes it print the colours of three points of a window after every
//! draw to stderr, for tests.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::{self, Read};
use std::ptr;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use sdl3_sys::everything::*;
use videoipc::{Fit, MAGIC, Message, read_message};

/// One element's picture, as a texture of the renderer it is drawn with.
struct Picture {
    texture: *mut SDL_Texture,
    texture_size: (u32, u32),
    /// The picture as last uploaded, to redraw after a resize.
    has_picture: bool,
    mirrored: bool,
    fit: Fit,
}

/// A window of its own for one element.
struct Window {
    window: *mut SDL_Window,
    renderer: *mut SDL_Renderer,
    picture: Picture,
    /// Hidden by the add-in (`visible: false`) or closed by the user.
    visible: bool,
}

/// A picture in the shared window of the tiled layout.
struct Tile {
    /// The element shown; `None` once it closed, while the place is kept for the next one.
    id: Option<u32>,
    /// When the element closed.
    left: Option<Instant>,
    picture: Picture,
    /// Hidden by the add-in.
    visible: bool,
}

/// The shared window of the tiled layout and its pictures, in the order they came.
struct Grid {
    window: *mut SDL_Window,
    renderer: *mut SDL_Renderer,
    tiles: Vec<Tile>,
    /// Closed by the user: hidden until a picture is added or shown again.
    closed: bool,
    shown: bool,
    dirty: bool,
}

/// What the add-in said about a window before its first frame, which is what opens it.
#[derive(Default)]
struct Pending {
    title: Option<String>,
    mirrored: Option<bool>,
    fit: Option<Fit>,
    visible: Option<bool>,
}

/// Things kept for a while after their owner is done with them, newest last.
struct Spares<T> {
    items: Vec<(Instant, T)>,
}

impl<T> Spares<T> {
    fn new() -> Self {
        Spares { items: Vec::new() }
    }

    fn keep(&mut self, item: T, now: Instant) {
        self.items.push((now, item));
    }

    /// The most recently kept one.
    fn take(&mut self) -> Option<T> {
        self.items.pop().map(|(_, item)| item)
    }

    /// Removes and returns the ones kept for `keep` or longer.
    fn expire(&mut self, now: Instant, keep: Duration) -> Vec<T> {
        let (old, fresh): (Vec<_>, Vec<_>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|(since, _)| now.duration_since(*since) >= keep);
        self.items = fresh;
        old.into_iter().map(|(_, item)| item).collect()
    }
}

struct App {
    /// Every camera picture in one window, instead of one window each.
    tiled: bool,
    /// The elements that show a shared screen, which always get a window of their own.
    screens: HashSet<u32>,
    grid: Option<Grid>,
    windows: HashMap<u32, Window>,
    pending: HashMap<u32, Pending>,
    /// When the first frame of an element without a window arrived.
    first_frame: HashMap<u32, Instant>,
    /// Windows of closed elements, open for the next element to take.
    spare: Spares<Window>,
    open_delay: Duration,
    keep: Duration,
    check: bool,
}

fn sdl_error() -> String {
    // SAFETY: SDL_GetError always returns a valid, NUL-terminated string.
    unsafe {
        CStr::from_ptr(SDL_GetError())
            .to_string_lossy()
            .into_owned()
    }
}

impl App {
    fn window(&mut self, id: u32, first_frame: Option<(u32, u32)>) -> Option<&mut Window> {
        if !self.windows.contains_key(&id) {
            let (fw, fh) = first_frame?;
            let said = self.pending.remove(&id).unwrap_or_default();
            let (mut w, how) = match self.spare.take() {
                Some(w) => (w, "reused"),
                None => {
                    let since = *self.first_frame.entry(id).or_insert_with(Instant::now);
                    if since.elapsed() < self.open_delay {
                        // Not yet: it may be gone again in a moment. Keep what was said.
                        self.pending.insert(id, said);
                        return None;
                    }
                    (Window::open(id, fw, fh)?, "opened")
                }
            };
            self.first_frame.remove(&id);
            w.apply(said);
            if self.check {
                eprintln!("window {id} {how}");
            }
            self.windows.insert(id, w);
        }
        self.windows.get_mut(&id)
    }

    /// Whether an element's picture goes into the shared window.
    fn in_grid(&self, id: u32) -> bool {
        self.tiled && !self.screens.contains(&id)
    }

    /// The tile of `id`, made on its first frame once that has kept coming for the open delay,
    /// or at once when a closed element's place is free to take over.
    fn tile(&mut self, id: u32) -> Option<&mut Tile> {
        let has = |g: &Option<Grid>| {
            g.as_ref()
                .is_some_and(|g| g.tiles.iter().any(|t| t.id == Some(id)))
        };
        if !has(&self.grid) {
            let free = self
                .grid
                .as_ref()
                .and_then(|g| {
                    g.tiles
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.id.is_none())
                        .max_by_key(|(_, t)| t.left)
                })
                .map(|(i, _)| i);
            if free.is_none() {
                let since = *self.first_frame.entry(id).or_insert_with(Instant::now);
                if since.elapsed() < self.open_delay {
                    return None;
                }
            }
            if self.grid.is_none() {
                self.grid = Some(Grid::open()?);
                if self.check {
                    eprintln!("grid opened");
                }
            }
            self.first_frame.remove(&id);
            let said = self.pending.remove(&id).unwrap_or_default();
            let grid = self.grid.as_mut()?;
            let tile = Tile {
                id: Some(id),
                left: None,
                picture: Picture::new(said.mirrored, said.fit),
                visible: said.visible != Some(false),
            };
            let how = match free {
                Some(i) => {
                    std::mem::replace(&mut grid.tiles[i], tile).picture.destroy();
                    "reused"
                }
                None => {
                    grid.tiles.push(tile);
                    "added"
                }
            };
            if self.check {
                eprintln!("tile {id} {how}");
            }
            grid.closed = false;
            grid.dirty = true;
        }
        self.grid
            .as_mut()?
            .tiles
            .iter_mut()
            .find(|t| t.id == Some(id))
    }

    /// The live tile of `id`, if it has one.
    fn tile_of(&mut self, id: u32) -> Option<&mut Tile> {
        self.grid
            .as_mut()?
            .tiles
            .iter_mut()
            .find(|t| t.id == Some(id))
    }

    fn mark_grid(&mut self) {
        if let Some(g) = self.grid.as_mut() {
            g.dirty = true;
        }
    }

    /// Takes an element's picture out of the shared window or its own window, for good: used
    /// when it turns out to belong in the other one.
    fn uproot(&mut self, id: u32) {
        if let Some(w) = self.windows.remove(&id) {
            w.destroy();
        }
        if let Some(g) = self.grid.as_mut()
            && let Some(i) = g.tiles.iter().position(|t| t.id == Some(id))
        {
            g.tiles.remove(i).picture.destroy();
            g.dirty = true;
        }
    }

    fn handle(&mut self, m: Message) {
        let check = self.check;
        match m {
            Message::Frame {
                window,
                width,
                height,
                planes,
            } if self.in_grid(window) => {
                let Some(renderer) = (match self.tile(window) {
                    Some(_) => self.grid.as_ref().map(|g| g.renderer),
                    None => None,
                }) else {
                    return;
                };
                if let Some(t) = self.tile_of(window) {
                    t.picture.upload(renderer, width, height, &planes);
                }
                self.mark_grid();
            }
            Message::Frame {
                window,
                width,
                height,
                planes,
            } => {
                let Some(w) = self.window(window, Some((width, height))) else {
                    return;
                };
                w.picture.upload(w.renderer, width, height, &planes);
                w.draw(check, window);
            }
            Message::Close { window } => {
                self.pending.remove(&window);
                self.first_frame.remove(&window);
                self.screens.remove(&window);
                let keep = !self.keep.is_zero();
                if let Some(g) = self.grid.as_mut()
                    && let Some(i) = g.tiles.iter().position(|t| t.id == Some(window))
                {
                    if keep && g.tiles[i].visible {
                        g.tiles[i].id = None;
                        g.tiles[i].left = Some(Instant::now());
                    } else {
                        g.tiles.remove(i).picture.destroy();
                    }
                    g.dirty = true;
                }
                if let Some(w) = self.windows.remove(&window) {
                    if w.visible && keep {
                        self.spare.keep(w, Instant::now());
                    } else {
                        w.destroy();
                    }
                }
            }
            Message::Screen { window, screen } => {
                let was = self.in_grid(window);
                if screen {
                    self.screens.insert(window);
                } else {
                    self.screens.remove(&window);
                }
                if was != self.in_grid(window) {
                    self.uproot(window);
                }
            }
            Message::Visible { window, visible } => {
                if let Some(t) = self.tile_of(window) {
                    t.visible = visible;
                    if let Some(g) = self.grid.as_mut() {
                        g.closed &= !visible;
                        g.dirty = true;
                    }
                    return;
                }
                match self.windows.get_mut(&window) {
                    Some(w) => w.set_visible(visible),
                    None => self.pending.entry(window).or_default().visible = Some(visible),
                }
            }
            Message::Mirror { window, mirrored } => {
                if let Some(t) = self.tile_of(window) {
                    t.picture.mirrored = mirrored;
                    self.mark_grid();
                    return;
                }
                match self.windows.get_mut(&window) {
                    Some(w) => {
                        w.picture.mirrored = mirrored;
                        w.draw(check, window);
                    }
                    None => self.pending.entry(window).or_default().mirrored = Some(mirrored),
                }
            }
            Message::Fit { window, fit } => {
                if let Some(t) = self.tile_of(window) {
                    t.picture.fit = fit;
                    self.mark_grid();
                    return;
                }
                match self.windows.get_mut(&window) {
                    Some(w) => {
                        w.picture.fit = fit;
                        w.draw(check, window);
                    }
                    None => self.pending.entry(window).or_default().fit = Some(fit),
                }
            }
            // The shared window has a title of its own.
            Message::Title { .. } if self.in_grid(m.window()) => {}
            Message::Title { window, title } => match self.windows.get(&window) {
                Some(w) => {
                    if let Ok(t) = CString::new(title) {
                        // SAFETY: the window is live and `t` is NUL-terminated.
                        unsafe { SDL_SetWindowTitle(w.window, t.as_ptr()) };
                    }
                }
                None => self.pending.entry(window).or_default().title = Some(title),
            },
        }
    }

    /// Redraws windows after the user resized or exposed them, and notes ones they closed.
    fn on_sdl_event(&mut self, ev: &SDL_Event) {
        // SAFETY: `type` is the first field of every variant of the union.
        let kind = SDL_EventType(unsafe { ev.r#type });
        let is = |k: SDL_EventType| kind == k;
        if !(is(SDL_EVENT_WINDOW_EXPOSED)
            || is(SDL_EVENT_WINDOW_RESIZED)
            || is(SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED)
            || is(SDL_EVENT_WINDOW_CLOSE_REQUESTED))
        {
            return;
        }
        // SAFETY: those are all window events, whose variant is `window`.
        let sdl_window = unsafe { ev.window.windowID };
        if let Some(g) = self.grid.as_mut()
            // SAFETY: the grid's window is live while the grid exists.
            && unsafe { SDL_GetWindowID(g.window) } == sdl_window
        {
            if is(SDL_EVENT_WINDOW_CLOSE_REQUESTED) {
                // The user closed it: hidden until a picture is added or shown again.
                g.closed = true;
            }
            g.dirty = true;
            return;
        }
        let check = self.check;
        let found = self.windows.iter_mut().find(|(_, w)| {
            // SAFETY: the window pointer is live while it is in the map.
            unsafe { SDL_GetWindowID(w.window) == sdl_window }
        });
        if let Some((id, w)) = found {
            if is(SDL_EVENT_WINDOW_CLOSE_REQUESTED) {
                // The user closed it: keep it hidden until the add-in shows it again.
                w.set_visible(false);
            } else {
                w.draw(check, *id);
            }
        }
    }
}

impl Window {
    /// Opens a window at a width of 640 and the picture's shape.
    fn open(id: u32, fw: u32, fh: u32) -> Option<Window> {
        let title = CString::new(format!("Teams video {id}")).ok()?;
        let height = (640.0 * f64::from(fh) / f64::from(fw.max(1)))
            .round()
            .max(1.0) as i32;
        // SAFETY: plain SDL calls with valid arguments; failures are checked.
        let (window, renderer) = unsafe {
            let window = SDL_CreateWindow(title.as_ptr(), 640, height, SDL_WINDOW_RESIZABLE);
            if window.is_null() {
                eprintln!("teams-redir-video: cannot open a window: {}", sdl_error());
                return None;
            }
            let renderer = SDL_CreateRenderer(window, ptr::null());
            if renderer.is_null() {
                eprintln!(
                    "teams-redir-video: cannot create a renderer: {}",
                    sdl_error()
                );
                SDL_DestroyWindow(window);
                return None;
            }
            SDL_SetRenderVSync(renderer, 1);
            (window, renderer)
        };
        Some(Window {
            window,
            renderer,
            picture: Picture::new(None, None),
            visible: true,
        })
    }

    /// Gives a new or taken-over window the settings its element asked for.
    fn apply(&mut self, said: Pending) {
        self.picture.mirrored = said.mirrored.unwrap_or(false);
        self.picture.fit = said.fit.unwrap_or(Fit::Contain);
        self.picture.has_picture = false;
        if let Some(Ok(t)) = said.title.map(CString::new) {
            // SAFETY: the window is live and `t` is NUL-terminated.
            unsafe { SDL_SetWindowTitle(self.window, t.as_ptr()) };
        }
        self.set_visible(said.visible != Some(false));
    }

    fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        // SAFETY: the window is live.
        unsafe {
            if visible {
                SDL_ShowWindow(self.window);
            } else {
                SDL_HideWindow(self.window);
            }
        }
    }

    fn draw(&mut self, check: bool, id: u32) {
        if !self.picture.has_picture || !self.visible {
            return;
        }
        let Some((ow, oh)) = output_size(self.renderer) else {
            return;
        };
        // SAFETY: the renderer is live.
        unsafe {
            SDL_SetRenderDrawColor(self.renderer, 0, 0, 0, 255);
            SDL_RenderClear(self.renderer);
            self.picture
                .draw(self.renderer, (0.0, 0.0, ow as f32, oh as f32));
            if check {
                report_samples(self.renderer, id, ow, oh);
            }
            SDL_RenderPresent(self.renderer);
        }
    }

    fn destroy(self) {
        self.picture.destroy();
        // SAFETY: each pointer is destroyed once, after the texture made with it.
        unsafe {
            SDL_DestroyRenderer(self.renderer);
            SDL_DestroyWindow(self.window);
        }
    }
}

/// The size of what a renderer draws into, if it has one.
fn output_size(renderer: *mut SDL_Renderer) -> Option<(i32, i32)> {
    let (mut w, mut h) = (0i32, 0i32);
    // SAFETY: the renderer is live; the sizes are on the stack.
    let ok = unsafe { SDL_GetCurrentRenderOutputSize(renderer, &mut w, &mut h) };
    (ok && w > 0 && h > 0).then_some((w, h))
}

impl Picture {
    fn new(mirrored: Option<bool>, fit: Option<Fit>) -> Picture {
        Picture {
            texture: ptr::null_mut(),
            texture_size: (0, 0),
            has_picture: false,
            mirrored: mirrored.unwrap_or(false),
            fit: fit.unwrap_or(Fit::Contain),
        }
    }

    fn upload(&mut self, renderer: *mut SDL_Renderer, width: u32, height: u32, planes: &[u8]) {
        // SAFETY: `renderer` is live and the texture, if any, was made with it; the planes are laid out and sized
        // as `videoipc` promises (checked when the message was read).
        unsafe {
            if self.texture.is_null() || self.texture_size != (width, height) {
                if !self.texture.is_null() {
                    SDL_DestroyTexture(self.texture);
                }
                self.texture = SDL_CreateTexture(
                    renderer,
                    SDL_PIXELFORMAT_IYUV,
                    SDL_TEXTUREACCESS_STREAMING,
                    width as i32,
                    height as i32,
                );
                if self.texture.is_null() {
                    eprintln!(
                        "teams-redir-video: cannot create a texture: {}",
                        sdl_error()
                    );
                    self.has_picture = false;
                    return;
                }
                SDL_SetTextureScaleMode(self.texture, SDL_SCALEMODE_LINEAR);
                self.texture_size = (width, height);
            }
            let (w, h) = (width as usize, height as usize);
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let (y, rest) = planes.split_at(w * h);
            let (u, v) = rest.split_at(cw * ch);
            let ok = SDL_UpdateYUVTexture(
                self.texture,
                ptr::null(),
                y.as_ptr(),
                w as i32,
                u.as_ptr(),
                cw as i32,
                v.as_ptr(),
                cw as i32,
            );
            self.has_picture = ok;
        }
    }

    /// Draws the picture into `cell` of what `renderer` draws, as its fit says.
    fn draw(&self, renderer: *mut SDL_Renderer, cell: Rect) {
        if !self.has_picture {
            return;
        }
        let (tw, th) = (self.texture_size.0 as f32, self.texture_size.1 as f32);
        let (src, dst) = place(self.fit, (tw, th), (cell.2, cell.3));
        let src = SDL_FRect {
            x: src.0,
            y: src.1,
            w: src.2,
            h: src.3,
        };
        let dst = SDL_FRect {
            x: cell.0 + dst.0,
            y: cell.1 + dst.1,
            w: dst.2,
            h: dst.3,
        };
        let flip = if self.mirrored {
            SDL_FLIP_HORIZONTAL
        } else {
            SDL_FLIP_NONE
        };
        // SAFETY: the texture was made with `renderer`, which is live; the rectangles are on the
        // stack.
        unsafe {
            SDL_RenderTextureRotated(renderer, self.texture, &src, &dst, 0.0, ptr::null(), flip);
        }
    }

    fn destroy(self) {
        if !self.texture.is_null() {
            // SAFETY: the texture is destroyed once, before its renderer.
            unsafe { SDL_DestroyTexture(self.texture) };
        }
    }
}

impl Grid {
    fn open() -> Option<Grid> {
        // SAFETY: plain SDL calls with valid arguments; failures are checked.
        unsafe {
            let window =
                SDL_CreateWindow(c"Teams call video".as_ptr(), 960, 540, SDL_WINDOW_RESIZABLE);
            if window.is_null() {
                eprintln!("teams-redir-video: cannot open a window: {}", sdl_error());
                return None;
            }
            let renderer = SDL_CreateRenderer(window, ptr::null());
            if renderer.is_null() {
                eprintln!(
                    "teams-redir-video: cannot create a renderer: {}",
                    sdl_error()
                );
                SDL_DestroyWindow(window);
                return None;
            }
            SDL_SetRenderVSync(renderer, 1);
            Some(Grid {
                window,
                renderer,
                tiles: Vec::new(),
                closed: false,
                shown: true,
                dirty: true,
            })
        }
    }

    /// Lets go of places kept for longer than `keep`; true when nothing is left.
    fn expire(&mut self, now: Instant, keep: Duration) -> bool {
        let before = self.tiles.len();
        let (gone, stay): (Vec<Tile>, Vec<Tile>) = std::mem::take(&mut self.tiles)
            .into_iter()
            .partition(|t| t.left.is_some_and(|left| now.duration_since(left) >= keep));
        self.tiles = stay;
        for t in gone {
            t.picture.destroy();
        }
        self.dirty |= self.tiles.len() != before;
        self.tiles.is_empty()
    }

    /// Shows or hides the window and redraws it, if something changed.
    fn draw(&mut self, check: bool) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let showing: Vec<&Tile> = self.tiles.iter().filter(|t| t.visible).collect();
        let shown = !showing.is_empty() && !self.closed;
        if shown != self.shown {
            self.shown = shown;
            // SAFETY: the window is live.
            unsafe {
                if shown {
                    SDL_ShowWindow(self.window);
                } else {
                    SDL_HideWindow(self.window);
                }
            }
        }
        if !shown {
            return;
        }
        let Some((ow, oh)) = output_size(self.renderer) else {
            return;
        };
        let cells = grid_cells(showing.len(), (ow as f32, oh as f32), GAP);
        // SAFETY: the renderer is live.
        unsafe {
            SDL_SetRenderDrawColor(self.renderer, 24, 24, 24, 255);
            SDL_RenderClear(self.renderer);
            for (t, cell) in showing.iter().zip(&cells) {
                t.picture.draw(self.renderer, *cell);
            }
            if check {
                for (t, cell) in showing.iter().zip(&cells) {
                    let name = t.id.map_or("kept".to_owned(), |id| id.to_string());
                    report_point(
                        self.renderer,
                        &format!("tile {name}"),
                        (cell.0 + cell.2 / 2.0) as i32,
                        (cell.1 + cell.3 / 2.0) as i32,
                    );
                }
            }
            SDL_RenderPresent(self.renderer);
        }
    }

    fn destroy(self) {
        for t in self.tiles {
            t.picture.destroy();
        }
        // SAFETY: each pointer is destroyed once, after the textures made with it.
        unsafe {
            SDL_DestroyRenderer(self.renderer);
            SDL_DestroyWindow(self.window);
        }
    }
}

/// Pixels between the pictures of the shared window, and around them.
const GAP: f32 = 4.0;

/// The cells of `n` pictures in an output of size `out`: as many columns as make a 16:9 picture
/// largest, rows filling the height, and a last row that is not full centred.
fn grid_cells(n: usize, out: (f32, f32), gap: f32) -> Vec<Rect> {
    const ASPECT: f32 = 16.0 / 9.0;
    if n == 0 {
        return Vec::new();
    }
    let cell = |cols: usize| {
        let rows = n.div_ceil(cols);
        (
            (out.0 - gap * (cols as f32 + 1.0)) / cols as f32,
            (out.1 - gap * (rows as f32 + 1.0)) / rows as f32,
        )
    };
    let cols = (1..=n)
        .max_by(|a, b| {
            let size = |cols| {
                let (w, h) = cell(cols);
                w.min(h * ASPECT).max(0.0)
            };
            // Ties go to more columns in a wide window and fewer in a tall one.
            let tie = if out.0 >= out.1 { a.cmp(b) } else { b.cmp(a) };
            size(*a).total_cmp(&size(*b)).then(tie)
        })
        .unwrap_or(1);
    let rows = n.div_ceil(cols);
    let (w, h) = cell(cols);
    let (w, h) = (w.max(1.0), h.max(1.0));
    (0..n)
        .map(|i| {
            let (row, col) = (i / cols, i % cols);
            let in_row = if row + 1 == rows { n - row * cols } else { cols } as f32;
            let left = (out.0 - in_row * w - (in_row - 1.0) * gap) / 2.0;
            (
                left + col as f32 * (w + gap),
                gap + row as f32 * (h + gap),
                w,
                h,
            )
        })
        .collect()
}

/// `(x, y, width, height)`.
type Rect = (f32, f32, f32, f32);

/// Where a picture of size `pic` goes in an output of size `out`: the part of the picture shown
/// (x, y, w, h) and the part of the output it fills.
fn place(fit: Fit, pic: (f32, f32), out: (f32, f32)) -> (Rect, Rect) {
    let whole = (0.0, 0.0, pic.0, pic.1);
    match fit {
        Fit::Fill => (whole, (0.0, 0.0, out.0, out.1)),
        Fit::Contain => {
            let scale = (out.0 / pic.0).min(out.1 / pic.1);
            let (w, h) = (pic.0 * scale, pic.1 * scale);
            (whole, ((out.0 - w) / 2.0, (out.1 - h) / 2.0, w, h))
        }
        Fit::Cover => {
            // Show the middle of the picture, in the output's shape.
            let scale = (out.0 / pic.0).max(out.1 / pic.1);
            let (w, h) = (out.0 / scale, out.1 / scale);
            (
                ((pic.0 - w) / 2.0, (pic.1 - h) / 2.0, w, h),
                (0.0, 0.0, out.0, out.1),
            )
        }
    }
}

/// Prints `window <id> left RRGGBB middle RRGGBB right RRGGBB` for three points of what was just
/// drawn: a quarter, half and three quarters of the way across the middle row.
///
/// # Safety
/// `renderer` must be live.
unsafe fn report_samples(renderer: *mut SDL_Renderer, id: u32, w: i32, h: i32) {
    // SAFETY: per the contract above; each surface is freed before the next is read.
    unsafe {
        let mut line = format!("window {id}");
        for (name, x) in [("left", w / 4), ("middle", w / 2), ("right", w * 3 / 4)] {
            let rect = SDL_Rect {
                x,
                y: h / 2,
                w: 1,
                h: 1,
            };
            let surface = SDL_RenderReadPixels(renderer, &rect);
            if surface.is_null() {
                eprintln!("window {id} {name} unreadable: {}", sdl_error());
                return;
            }
            let (mut r, mut g, mut b, mut a) = (0u8, 0u8, 0u8, 0u8);
            SDL_ReadSurfacePixel(surface, 0, 0, &mut r, &mut g, &mut b, &mut a);
            SDL_DestroySurface(surface);
            line.push_str(&format!(" {name} {r:02X}{g:02X}{b:02X}"));
        }
        eprintln!("{line}");
    }
}

/// Prints `<name> RRGGBB` for the colour at (x, y) of what was just drawn.
///
/// # Safety
/// `renderer` must be live.
unsafe fn report_point(renderer: *mut SDL_Renderer, name: &str, x: i32, y: i32) {
    // SAFETY: per the contract above.
    unsafe {
        let rect = SDL_Rect { x, y, w: 1, h: 1 };
        let surface = SDL_RenderReadPixels(renderer, &rect);
        if surface.is_null() {
            eprintln!("{name} unreadable: {}", sdl_error());
            return;
        }
        let (mut r, mut g, mut b, mut a) = (0u8, 0u8, 0u8, 0u8);
        SDL_ReadSurfacePixel(surface, 0, 0, &mut r, &mut g, &mut b, &mut a);
        SDL_DestroySurface(surface);
        eprintln!("{name} {r:02X}{g:02X}{b:02X}");
    }
}

/// Reads messages on a thread and wakes the SDL loop for each, so a frame is drawn at once.
fn read_input(wake: u32) -> Receiver<Message> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut magic = [0u8; 4];
        if stdin.read_exact(&mut magic).is_err() || magic != MAGIC {
            eprintln!("teams-redir-video: not started by the add-in (bad stream header)");
            std::process::exit(2);
        }
        loop {
            match read_message(&mut stdin) {
                Ok(Some(m)) => {
                    if tx.send(m).is_err() {
                        break;
                    }
                    // SAFETY: SDL_PushEvent may be called from any thread.
                    unsafe {
                        let mut ev: SDL_Event = std::mem::zeroed();
                        ev.r#type = wake;
                        SDL_PushEvent(&mut ev);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    eprintln!("teams-redir-video: {e}");
                    break;
                }
            }
        }
        // The add-in is gone or the stream broke: wake the loop so it can see the channel closed.
        // SAFETY: as above.
        unsafe {
            let mut ev: SDL_Event = std::mem::zeroed();
            ev.r#type = wake;
            SDL_PushEvent(&mut ev);
        }
    });
    rx
}

fn main() {
    let check = std::env::var_os("TEAMS_REDIR_VIDEO_CHECK").is_some();
    // SAFETY: plain SDL setup calls; strings are NUL-terminated literals.
    let wake = unsafe {
        SDL_SetHint(SDL_HINT_APP_ID, c"teams-redir-video".as_ptr());
        SDL_SetAppMetadata(
            c"Teams video".as_ptr(),
            c"0.1".as_ptr(),
            c"teams-redir-video".as_ptr(),
        );
        if !SDL_Init(SDL_INIT_VIDEO) {
            eprintln!("teams-redir-video: cannot start SDL video: {}", sdl_error());
            std::process::exit(1);
        }
        SDL_RegisterEvents(1)
    };
    let rx = read_input(wake);
    let millis = |name: &str, default: u64| {
        let ms = std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default);
        Duration::from_millis(ms)
    };
    let tiled = match std::env::var("TEAMS_REDIR_VIDEO_LAYOUT").as_deref() {
        Ok("tiled") => true,
        Ok("windows") | Err(_) => false,
        Ok(other) => {
            eprintln!("teams-redir-video: unknown TEAMS_REDIR_VIDEO_LAYOUT {other:?}, using windows");
            false
        }
    };
    let mut app = App {
        tiled,
        screens: HashSet::new(),
        grid: None,
        windows: HashMap::new(),
        pending: HashMap::new(),
        first_frame: HashMap::new(),
        spare: Spares::new(),
        open_delay: millis("TEAMS_REDIR_VIDEO_OPEN_DELAY_MS", 700),
        keep: millis("TEAMS_REDIR_VIDEO_KEEP_MS", 5000),
        check,
    };
    'run: loop {
        // SAFETY: `ev` is written by SDL before it is read.
        let mut ev: SDL_Event = unsafe { std::mem::zeroed() };
        // Wait for anything, but not forever: a closed channel is noticed through the wake event.
        let got = unsafe { SDL_WaitEventTimeout(&mut ev, 250) };
        if got {
            app.on_sdl_event(&ev);
            if SDL_EventType(unsafe { ev.r#type }) == SDL_EVENT_QUIT {
                break 'run;
            }
        }
        // Everything that has arrived: controls in order, and only the newest frame of a window.
        let mut batch = Vec::new();
        loop {
            match rx.recv_timeout(Duration::ZERO) {
                Ok(m) => batch.push(m),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    for m in coalesce(batch) {
                        app.handle(m);
                    }
                    break 'run;
                }
            }
        }
        for m in coalesce(batch) {
            app.handle(m);
        }
        for w in app.spare.expire(Instant::now(), app.keep) {
            w.destroy();
        }
        if let Some(g) = app.grid.as_mut() {
            if g.expire(Instant::now(), app.keep) {
                if let Some(g) = app.grid.take() {
                    g.destroy();
                }
            } else {
                g.draw(check);
            }
        }
    }
    if let Some(g) = app.grid.take() {
        g.destroy();
    }
    for (_, w) in app.windows.drain() {
        w.destroy();
    }
    for w in app.spare.expire(Instant::now(), Duration::ZERO) {
        w.destroy();
    }
    // SAFETY: nothing of SDL's is used after this.
    unsafe { SDL_Quit() };
}

/// Drops frames that a later frame of the same window supersedes; everything else stays in order.
fn coalesce(batch: Vec<Message>) -> Vec<Message> {
    let mut newest: HashMap<u32, usize> = HashMap::new();
    for (i, m) in batch.iter().enumerate() {
        if matches!(m, Message::Frame { .. }) {
            newest.insert(m.window(), i);
        }
    }
    batch
        .into_iter()
        .enumerate()
        .filter(|(i, m)| !matches!(m, Message::Frame { .. }) || newest.get(&m.window()) == Some(i))
        .map(|(_, m)| m)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contain_letterboxes_cover_crops_fill_stretches() {
        let close = |a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)| {
            [a.0 - b.0, a.1 - b.1, a.2 - b.2, a.3 - b.3]
                .iter()
                .all(|d| d.abs() < 0.01)
        };
        // A 16:9 picture in a square 100x100 output.
        let pic = (160.0, 90.0);
        let out = (100.0, 100.0);
        let (src, dst) = place(Fit::Contain, pic, out);
        assert!(close(src, (0.0, 0.0, 160.0, 90.0)));
        assert!(close(dst, (0.0, 21.875, 100.0, 56.25)), "{dst:?}");
        // Cover shows the middle 90x90 of the picture, over the whole output.
        let (src, dst) = place(Fit::Cover, pic, out);
        assert!(close(dst, (0.0, 0.0, 100.0, 100.0)));
        assert!(close(src, (35.0, 0.0, 90.0, 90.0)), "{src:?}");
        let (src, dst) = place(Fit::Fill, pic, out);
        assert!(close(src, (0.0, 0.0, 160.0, 90.0)));
        assert!(close(dst, (0.0, 0.0, 100.0, 100.0)));
    }

    #[test]
    fn the_grid_picks_the_columns_that_make_pictures_largest() {
        let (w, h) = (1600.0, 900.0);
        // One picture fills the window, less the gap.
        assert_eq!(grid_cells(1, (w, h), 0.0), vec![(0.0, 0.0, w, h)]);
        // Two in a wide window sit side by side; in a tall one, above each other.
        let two = grid_cells(2, (w, h), 0.0);
        assert_eq!((two[0].1, two[1].1, two[1].0), (0.0, 0.0, 800.0));
        let tall = grid_cells(2, (900.0, 1600.0), 0.0);
        assert_eq!((tall[0].0, tall[1].0, tall[1].1), (0.0, 0.0, 800.0));
        // Four make two by two.
        let four = grid_cells(4, (w, h), 0.0);
        assert_eq!(four[3], (800.0, 450.0, 800.0, 450.0));
        // Three: two on top and one centred under them.
        let three = grid_cells(3, (w, h), 0.0);
        assert_eq!(three[2], (400.0, 450.0, 800.0, 450.0));
        // Gaps go around and between the pictures, which never overlap.
        let gapped = grid_cells(4, (w, h), 4.0);
        assert_eq!(gapped[0], (4.0, 4.0, 794.0, 444.0));
        assert_eq!(gapped[3].0 + gapped[3].2, w - 4.0);
        assert!(grid_cells(0, (w, h), 4.0).is_empty());
    }

    #[test]
    fn spares_come_back_newest_first_and_expire_by_age() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut spares = Spares::new();
        spares.keep("old", at(0));
        spares.keep("new", at(4));
        // At 5 s only the first has been kept for 5 s.
        assert_eq!(spares.expire(at(5), Duration::from_secs(5)), vec!["old"]);
        spares.keep("newer", at(6));
        assert_eq!(spares.take(), Some("newer"));
        assert_eq!(spares.take(), Some("new"));
        assert_eq!(spares.take(), None);
    }

    #[test]
    fn only_the_newest_frame_per_window_survives() {
        let f = |w: u32, tag: u8| Message::Frame {
            window: w,
            width: 2,
            height: 2,
            planes: vec![tag; 6],
        };
        let kept = coalesce(vec![
            f(1, 1),
            Message::Mirror {
                window: 1,
                mirrored: true,
            },
            f(1, 2),
            f(2, 3),
            Message::Close { window: 2 },
        ]);
        assert_eq!(
            kept,
            vec![
                Message::Mirror {
                    window: 1,
                    mirrored: true
                },
                f(1, 2),
                f(2, 3),
                Message::Close { window: 2 },
            ]
        );
    }
}
