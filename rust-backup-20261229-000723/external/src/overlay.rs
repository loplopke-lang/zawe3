//! ImGui overlay on Win32 + OpenGL with magenta color-key (LWA_COLORKEY).

use glow::HasContext;
use imgui::{Condition, Context as ImContext, Ui};
use imgui_glow_renderer::AutoRenderer;
use shared::SinkyShared;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetDC, ReleaseDC, ScreenToClient, HDC};
use windows::Win32::Graphics::OpenGL::{
    wglCreateContext, wglDeleteContext, wglGetProcAddress, wglMakeCurrent, ChoosePixelFormat,
    SetPixelFormat, SwapBuffers, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE,
    PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_END, VK_INSERT, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GetClientRect,
    GetCursorPos, GetWindowLongPtrW, GetWindowTextA, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, LoadCursorW, PeekMessageW, PostQuitMessage, RegisterClassExW,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    CS_OWNDC, GWL_EXSTYLE, GWLP_USERDATA, HMENU, HWND_TOPMOST, IDC_ARROW, LWA_COLORKEY, MSG,
    PM_REMOVE, SW_SHOWNA, SWP_NOACTIVATE, WM_DESTROY, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

const COLOR_KEY: COLORREF = COLORREF(0x00FF00FF);

static INSERT_WAS: AtomicBool = AtomicBool::new(false);

struct GlCtx {
    hdc: HDC,
    hglrc: HGLRC,
}

struct App {
    shared: *mut SinkyShared,
    game_pid: u32,
    hwnd: HWND,
    gl: GlCtx,
    imgui: ImContext,
    renderer: AutoRenderer,
    menu: bool,
    game_hwnd: Option<isize>,
    last_enum: Instant,
    last_geom: (i32, i32, i32, i32),
    last_frame: Instant,
    running: bool,
}

unsafe impl Send for App {}

pub fn run(shared: *mut SinkyShared, game_pid: u32) -> Result<(), String> {
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = w!("SinkyImGuiOverlay");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_OWNDC,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            class,
            w!("SinkyExternal"),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            800,
            600,
            None,
            HMENU::default(),
            hinst,
            None,
        )
        .map_err(|e| e.to_string())?;

        SetLayeredWindowAttributes(hwnd, COLOR_KEY, 0, LWA_COLORKEY).map_err(|e| e.to_string())?;
        let _ = ShowWindow(hwnd, SW_SHOWNA);

        let gl = create_gl(hwnd)?;
        wglMakeCurrent(gl.hdc, gl.hglrc).map_err(|e| e.to_string())?;
        disable_vsync();

        let glow = glow::Context::from_loader_function(|name| {
            let cname = match std::ffi::CString::new(name) {
                Ok(c) => c,
                Err(_) => return std::ptr::null(),
            };
            let p = wglGetProcAddress(windows::core::PCSTR(cname.as_ptr() as _));
            if let Some(p) = p {
                return p as *const _;
            }
            if let Ok(opengl) = GetModuleHandleW(w!("opengl32.dll")) {
                if let Some(p) = GetProcAddress(opengl, windows::core::PCSTR(cname.as_ptr() as _)) {
                    return p as *const _;
                }
            }
            std::ptr::null()
        });

        let mut imgui = ImContext::create();
        imgui.set_ini_filename(None);
        imgui.style_mut().window_rounding = 4.0;
        let renderer = AutoRenderer::new(glow, &mut imgui).map_err(|e| e.to_string())?;

        let mut app = Box::new(App {
            shared,
            game_pid,
            hwnd,
            gl,
            imgui,
            renderer,
            menu: false,
            game_hwnd: None,
            last_enum: Instant::now() - Duration::from_secs(1),
            last_geom: (0, 0, 0, 0),
            last_frame: Instant::now(),
            running: true,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *app as *mut App as isize);

        let mut msg = MSG::default();
        while app.running {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_DESTROY {
                    app.running = false;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if !app.running {
                break;
            }

            let insert_down = GetAsyncKeyState(VK_INSERT.0 as i32) as u16 & 0x8000 != 0;
            let was = INSERT_WAS.load(Ordering::Relaxed);
            if insert_down && !was {
                app.menu = !app.menu;
                set_clickthrough(hwnd, !app.menu);
            }
            INSERT_WAS.store(insert_down, Ordering::Relaxed);

            if GetAsyncKeyState(VK_END.0 as i32) as u16 & 1 != 0 {
                (*app.shared).unload = 1;
                app.running = false;
                break;
            }

            sync_to_game(&mut app);
            render_frame(&mut app);
        }

        wglMakeCurrent(HDC::default(), HGLRC::default()).ok();
        let _ = wglDeleteContext(app.gl.hglrc);
        let _ = ReleaseDC(hwnd, app.gl.hdc);
        let _ = DestroyWindow(hwnd);
        drop(app);
        Ok(())
    }
}

unsafe fn disable_vsync() {
    type SwapIntervalFn = unsafe extern "system" fn(i32) -> i32;
    let name = std::ffi::CString::new("wglSwapIntervalEXT").unwrap();
    let p = wglGetProcAddress(windows::core::PCSTR(name.as_ptr() as _));
    if let Some(p) = p {
        let f: SwapIntervalFn = std::mem::transmute(p);
        let _ = f(0);
    }
}

unsafe fn create_gl(hwnd: HWND) -> Result<GlCtx, String> {
    let hdc = GetDC(hwnd);
    if hdc.is_invalid() {
        return Err("GetDC failed".into());
    }
    let pfd = PIXELFORMATDESCRIPTOR {
        nSize: std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16,
        nVersion: 1,
        dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
        iPixelType: PFD_TYPE_RGBA,
        cColorBits: 32,
        iLayerType: PFD_MAIN_PLANE.0 as u8,
        ..Default::default()
    };
    let pf = ChoosePixelFormat(hdc, &pfd);
    if pf == 0 {
        return Err("ChoosePixelFormat failed".into());
    }
    SetPixelFormat(hdc, pf, &pfd).map_err(|e| e.to_string())?;
    let hglrc = wglCreateContext(hdc).map_err(|e| e.to_string())?;
    Ok(GlCtx { hdc, hglrc })
}

unsafe fn set_clickthrough(hwnd: HWND, on: bool) {
    let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    ex |= WS_EX_LAYERED.0 as isize
        | WS_EX_TOPMOST.0 as isize
        | WS_EX_TOOLWINDOW.0 as isize
        | WS_EX_NOACTIVATE.0 as isize;
    if on {
        ex |= WS_EX_TRANSPARENT.0 as isize;
    } else {
        ex &= !(WS_EX_TRANSPARENT.0 as isize);
    }
    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
}

unsafe fn sync_to_game(app: &mut App) {
    let now = Instant::now();
    if now.duration_since(app.last_enum) >= Duration::from_millis(400)
        || app
            .game_hwnd
            .map(|h| !IsWindow(HWND(h as _)).as_bool())
            .unwrap_or(true)
    {
        app.last_enum = now;
        if let Some(h) = find_game_hwnd(app.game_pid) {
            app.game_hwnd = Some(h.0 as isize);
        }
    }
    let Some(raw) = app.game_hwnd else {
        return;
    };
    let game = HWND(raw as _);
    let mut rc = RECT::default();
    if GetClientRect(game, &mut rc).is_err() {
        return;
    }
    let mut tl = POINT { x: 0, y: 0 };
    let mut br = POINT {
        x: rc.right,
        y: rc.bottom,
    };
    let _ = ClientToScreen(game, &mut tl);
    let _ = ClientToScreen(game, &mut br);
    let geom = (tl.x, tl.y, (br.x - tl.x).max(1), (br.y - tl.y).max(1));
    if geom != app.last_geom {
        app.last_geom = geom;
        let _ = SetWindowPos(
            app.hwnd,
            HWND_TOPMOST,
            geom.0,
            geom.1,
            geom.2,
            geom.3,
            SWP_NOACTIVATE,
        );
    }
}

unsafe fn render_frame(app: &mut App) {
    let _ = wglMakeCurrent(app.gl.hdc, app.gl.hglrc);

    let mut rc = RECT::default();
    let _ = GetClientRect(app.hwnd, &mut rc);
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    let now = Instant::now();
    let dt = now
        .duration_since(app.last_frame)
        .as_secs_f32()
        .max(1.0 / 120.0);
    app.last_frame = now;

    {
        let io = app.imgui.io_mut();
        io.display_size = [w as f32, h as f32];
        io.delta_time = dt;

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = ScreenToClient(app.hwnd, &mut pt);
        io.mouse_pos = [pt.x as f32, pt.y as f32];
        io.mouse_down[0] = GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0;
        io.mouse_down[1] = GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000 != 0;
    }

    let gl = app.renderer.gl_context();
    gl.clear_color(1.0, 0.0, 1.0, 1.0);
    gl.clear(glow::COLOR_BUFFER_BIT);
    gl.viewport(0, 0, w, h);

    let menu = app.menu;
    let shared = app.shared;
    let fps = if dt > 0.0 { 1.0 / dt } else { 0.0 };
    let ui = app.imgui.frame();
    draw_ui(ui, shared, menu, w as f32, h as f32, fps);

    let draw_data = app.imgui.render();
    let _ = app.renderer.render(draw_data);
    let _ = SwapBuffers(app.gl.hdc);
}

fn draw_ui(ui: &Ui, shared: *mut SinkyShared, menu: bool, cw: f32, ch: f32, fps: f32) {
    let sh = unsafe { &mut *shared };
    let fb_w = sh.fb_w.max(1) as f32;
    let fb_h = sh.fb_h.max(1) as f32;
    let sx = cw / fb_w;
    let sy = ch / fb_h;
    let dl = ui.get_background_draw_list();

    dl.add_text(
        [10.0, 10.0],
        [0.47, 1.0, 0.63, 1.0],
        format!("Sinky EXTERNAL (ImGui)  {fps:.0} FPS"),
    );
    if sh.freecam_active != 0 {
        dl.add_text(
            [10.0, 26.0],
            [0.6, 0.85, 1.0, 1.0],
            format!("FREECAM  {:.1} m", sh.freecam_dist),
        );
    }

    if sh.enable_chest_esp != 0 {
        let n = sh.chest_onscreen.clamp(0, 256) as usize;
        for i in 0..n {
            let c = sh.chests[i];
            if c.ok == 0 {
                continue;
            }
            let p = [c.sx * sx, c.sy * sy];
            dl.add_circle(p, 5.0, [1.0, 0.78, 0.16, 1.0])
                .filled(true)
                .build();
            dl.add_text([p[0] + 8.0, p[1] - 8.0], [1.0, 0.9, 0.3, 1.0], "Chest");
        }
    }

    if sh.enable_player_esp != 0 {
        let n = sh.player_onscreen.clamp(0, 64) as usize;
        for i in 0..n {
            let pl = sh.players[i];
            if pl.ok == 0 {
                continue;
            }
            let mut x1 = pl.x1 * sx;
            let mut y1 = pl.y1 * sy;
            let mut x2 = pl.x2 * sx;
            let mut y2 = pl.y2 * sy;
            if x2 < x1 {
                std::mem::swap(&mut x1, &mut x2);
            }
            if y2 < y1 {
                std::mem::swap(&mut y1, &mut y2);
            }
            let t = 2.0;
            let wh = [1.0, 1.0, 1.0, 1.0];
            dl.add_rect([x1, y1], [x2, y1 + t], wh).filled(true).build();
            dl.add_rect([x1, y2 - t], [x2, y2], wh).filled(true).build();
            dl.add_rect([x1, y1], [x1 + t, y2], wh).filled(true).build();
            dl.add_rect([x2 - t, y1], [x2, y2], wh).filled(true).build();

            let ratio = if pl.max_hp > 0.0 {
                (pl.hp / pl.max_hp).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bar_w = 6.0;
            let gap = 3.0;
            let bx1 = x1 - gap - bar_w;
            let bx2 = x1 - gap;
            dl.add_rect([bx1, y1], [bx2, y2], [0.0, 0.0, 0.0, 1.0])
                .filled(true)
                .build();
            let filled = (y2 - y1) * ratio;
            let hp = [1.0 - ratio, ratio, 0.16, 1.0];
            dl.add_rect([bx1, y2 - filled], [bx2, y2], hp)
                .filled(true)
                .build();
        }
    }

    if menu {
        ui.window("Sinky Project")
            .size([360.0, 640.0], Condition::FirstUseEver)
            .position([40.0, 40.0], Condition::FirstUseEver)
            .build(|| {
                ui.text("HYBRID | Fabric 26.1.x | ImGui");
                ui.text(format!("MC: {}", sh.version_str()));
                ui.text(format!(
                    "Internal: {}",
                    if sh.ready != 0 { "ONLINE" } else { "OFFLINE" }
                ));
                ui.text(format!("JNI: {}", if sh.jni_ok != 0 { "OK" } else { "..." }));
                ui.text(format!("Status: {}", sh.status_str()));
                ui.separator();

                ui.text("VISUALS");
                let mut air = sh.enable_airjump != 0;
                if ui.checkbox("AirJump", &mut air) {
                    sh.enable_airjump = u32::from(air);
                }
                if sh.enable_flight != 0 {
                    ui.text("  (idle while Flight is on)");
                }
                let mut chest = sh.enable_chest_esp != 0;
                if ui.checkbox("Chest ESP", &mut chest) {
                    sh.enable_chest_esp = u32::from(chest);
                }
                ui.text(format!(
                    "Chests found: {}  |  On screen: {}",
                    sh.chest_count, sh.chest_onscreen
                ));
                let mut pesp = sh.enable_player_esp != 0;
                if ui.checkbox("Player ESP", &mut pesp) {
                    sh.enable_player_esp = u32::from(pesp);
                }
                ui.text(format!(
                    "Players: {}  |  boxes: {}",
                    sh.player_count, sh.player_onscreen
                ));
                let mut hit = sh.enable_hitbox != 0;
                if ui.checkbox("Hitbox Expand", &mut hit) {
                    sh.enable_hitbox = u32::from(hit);
                }
                let mut expand = sh.hitbox_expand;
                if ui.slider("Expand", 0.0, 3.0, &mut expand) {
                    sh.hitbox_expand = expand;
                }
                ui.text(format!("Players expanded: {}", sh.hitbox_players));
                ui.separator();

                ui.text("MOVEMENT");
                let mut flight = sh.enable_flight != 0;
                if ui.checkbox("Flight", &mut flight) {
                    sh.enable_flight = u32::from(flight);
                }
                ui.disabled(!flight, || {
                    let mut hs = sh.flight_hspeed;
                    if ui.slider("H-Speed b/s", 0.5, 40.0, &mut hs) {
                        sh.flight_hspeed = hs;
                    }
                    let mut vs = sh.flight_vspeed;
                    if ui.slider("V-Speed b/s", 0.1, 2.0, &mut vs) {
                        sh.flight_vspeed = vs;
                    }
                    ui.text("  11.0 b/s = vanilla creative");
                    ui.text("  SPACE up | SHIFT down");
                });
                let mut nofall = sh.enable_nofall != 0;
                if ui.checkbox("NoFall", &mut nofall) {
                    sh.enable_nofall = u32::from(nofall);
                }
                let mut timer = sh.enable_timer != 0;
                if ui.checkbox("Timer", &mut timer) {
                    sh.enable_timer = u32::from(timer);
                }
                ui.disabled(!timer, || {
                    let mut ts = sh.timer_speed;
                    if ui.slider("Speed x", 0.5, 2.0, &mut ts) {
                        sh.timer_speed = ts;
                    }
                    ui.text(format!("  {:.2}x", sh.timer_speed));
                });
                ui.separator();

                ui.text("CAMERA");
                let mut fc = sh.enable_freecam != 0;
                if ui.checkbox("FreeCam", &mut fc) {
                    sh.enable_freecam = u32::from(fc);
                }
                ui.disabled(!fc, || {
                    let mut hs = sh.freecam_hspeed;
                    if ui.slider("Move b/s", 0.5, 40.0, &mut hs) {
                        sh.freecam_hspeed = hs;
                    }
                    let mut vs = sh.freecam_vspeed;
                    if ui.slider("Vert b/s", 0.1, 20.0, &mut vs) {
                        sh.freecam_vspeed = vs;
                    }
                    ui.text("  WASD move | SPACE/SHIFT height");
                });
                if sh.freecam_active != 0 {
                    ui.text(format!("  detached: {:.1} m", sh.freecam_dist));
                }
                ui.separator();
                ui.text("INSERT menu | END exit+unload");
                ui.text("SPACE fly / airjump (in-game)");
            });
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

struct EnumCtx {
    pid: u32,
    hwnd: HWND,
    found_mc: bool,
}

fn find_game_hwnd(pid: u32) -> Option<HWND> {
    let mut ctx = EnumCtx {
        pid,
        hwnd: HWND::default(),
        found_mc: false,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize));
    }
    if ctx.hwnd.0.is_null() {
        None
    } else {
        Some(ctx.hwnd)
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lp: LPARAM) -> windows::Win32::Foundation::BOOL {
    let ctx = &mut *(lp.0 as *mut EnumCtx);
    let mut p = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut p));
    if p != ctx.pid || !IsWindowVisible(hwnd).as_bool() {
        return TRUE;
    }
    let mut title = [0u8; 256];
    GetWindowTextA(hwnd, &mut title);
    let s = String::from_utf8_lossy(&title).to_ascii_lowercase();
    if s.contains("minecraft") {
        ctx.hwnd = hwnd;
        ctx.found_mc = true;
        return windows::Win32::Foundation::BOOL(0);
    }
    if !ctx.found_mc && ctx.hwnd.0.is_null() {
        ctx.hwnd = hwnd;
    }
    TRUE
}
