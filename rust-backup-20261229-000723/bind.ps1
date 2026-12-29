$ErrorActionPreference = "Stop"
Set-Location "C:\Users\Zawertun\Music\rust-backup-20261229-000723"

function Patch($path, $pairs) {
  Copy-Item $path "$path.bak" -Force
  $s = [IO.File]::ReadAllText($path).Replace("`r`n", "`n")
  foreach ($p in $pairs) {
    if (-not $s.Contains($p[0])) { throw "nie znaleziono w ${path}: $($p[0])" }
    $s = $s.Replace($p[0], $p[1])
  }
  [IO.File]::WriteAllText($path, $s, (New-Object System.Text.UTF8Encoding($false)))
  Write-Host "OK $path"
}

Patch "shared\src\lib.rs" @(
  @(
@'
    pub fastbreak_mult: f32,
'@,
@'
    pub fastbreak_mult: f32,
    pub fastbreak_key: u32,
'@
  ),
  @(
@'
            fastbreak_mult: 4.0,
'@,
@'
            fastbreak_mult: 4.0,
            fastbreak_key: 0,
'@
  )
)

Patch "external\src\main.rs" @(
  @(
@'
        shared.fastbreak_mult = 4.0;
'@,
@'
        shared.fastbreak_mult = 4.0;
        shared.fastbreak_key = 0;
'@
  )
)

Patch "external\src\overlay.rs" @(
  @(
@'
    menu: bool,
'@,
@'
    menu: bool,
    bind_wait: bool,
    last_keys: [bool; 256],
'@
  ),
  @(
@'
            menu: false,
'@,
@'
            menu: false,
            bind_wait: false,
            last_keys: [false; 256],
'@
  ),
  @(
@'
    let menu = app.menu;
'@,
@'
    if app.bind_wait {
        for vk in 0x08u16..=0xFF {
            let down = unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
            if down && !app.last_keys[vk as usize] {
                if vk == 0x1B {
                    app.bind_wait = false;
                } else {
                    unsafe { (*app.shared).fastbreak_key = vk as u32 };
                    app.bind_wait = false;
                }
                break;
            }
        }
    }
    for vk in 0x01u16..=0xFF {
        app.last_keys[vk as usize] = unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
    }

    let menu = app.menu;
'@
  ),
  @(
@'
    draw_ui(ui, shared, menu, w as f32, h as f32, fps);
'@,
@'
    draw_ui(ui, shared, menu, w as f32, h as f32, fps, &mut app.bind_wait);
'@
  ),
  @(
@'
fn draw_ui(ui: &Ui, shared: *mut SinkyShared, menu: bool, cw: f32, ch: f32, fps: f32) {
'@,
@'
fn key_name(vk: u32) -> String {
    match vk {
        0 => "LMB".into(),
        0x09 => "TAB".into(),
        0x0D => "ENTER".into(),
        0x10 => "SHIFT".into(),
        0x11 => "CTRL".into(),
        0x12 => "ALT".into(),
        0x1B => "ESC".into(),
        0x20 => "SPACE".into(),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        _ => format!("0x{vk:02X}"),
    }
}

fn draw_ui(
    ui: &Ui,
    shared: *mut SinkyShared,
    menu: bool,
    cw: f32,
    ch: f32,
    fps: f32,
    bind_wait: &mut bool,
) {
'@
  ),
  @(
@'
                ui.disabled(!fbr, || {
                    let mut fm = sh.fastbreak_mult;
                    if ui.slider("Calls/tick", 1.0, 16.0, &mut fm) {
                        sh.fastbreak_mult = fm;
                    }
                    ui.text("  hold LMB on a block");
                });
'@,
@'
                ui.disabled(!fbr, || {
                    let mut fm = sh.fastbreak_mult;
                    if ui.slider("Calls/tick", 1.0, 16.0, &mut fm) {
                        sh.fastbreak_mult = fm;
                    }
                    ui.text(format!("  key: {}", key_name(sh.fastbreak_key)));
                    if ui.button("Bind") {
                        *bind_wait = true;
                    }
                    ui.same_line();
                    if ui.button("Clear") {
                        sh.fastbreak_key = 0;
                    }
                    if *bind_wait {
                        ui.text("  press a key (ESC cancels)...");
                    }
                    ui.text("  0 = LMB");
                });
'@
  )
)

Patch "internal\src\worker.rs" @(
  @(
@'
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_fastbreak)) } != 0;
    if !enable || !key_down(VK_LBUTTON.0) {
        return;
    }
'@,
@'
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_fastbreak)) } != 0;
    if !enable {
        return;
    }
    let bind = unsafe { packed_read(ptr::addr_of!((*shared).fastbreak_key)) } as u16;
    let held = if bind == 0 {
        key_down(VK_LBUTTON.0)
    } else {
        key_down(bind)
    };
    if !held {
        return;
    }
'@
  )
)