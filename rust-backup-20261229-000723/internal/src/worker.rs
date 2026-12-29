//! Hybrid internal worker — JVM attach, mapping cache, feature ticks.
//!
//! JNI notes: class/block handles in Cache are GlobalRefs (survive across
//! local-frame churn). Method/field IDs are JVM-stable for the class lifetime.
//! Locals from Call*/Get* are deleted promptly to avoid exhausting the local table.
//!
//! Movement features (Flight / NoFall / Timer / FreeCam) use only vanilla APIs:
//! Abilities.flying + setFlyingSpeed, Entity.onGround spoofing,
//! Minecraft.timer.msPerTick, and Minecraft.setCameraEntity on a client-side
//! ArmorStand. Everything is restored on disable and on unload.

use crate::jvmti::{self, JvmtiEnv, JVMTI_VERSION_1_2};
use crate::mem::{packed_read, packed_write, set_status, SharedMap};
use crate::w2s::{self, EspCam, Mat4};
use crate::{log_info, RUN, SELF_MODULE, SHARED_PTR};
use jni::objects::{
    GlobalRef, JClass, JFieldID, JMethodID, JObject, JStaticFieldID, JStaticMethodID, JString,
    JValue, JValueGen,
};
use jni::signature::{JavaType, Primitive, ReturnType};
use jni::sys::{jint, jvalue, JNI_OK, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use shared::{SinkyChest, SinkyPlayer, SinkyShared};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows::core::PCSTR;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    FreeLibraryAndExitThread, GetModuleHandleW, GetProcAddress,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_A, VK_D, VK_DELETE, VK_LBUTTON, VK_S, VK_SHIFT, VK_SPACE, VK_W,
};

type JniGetCreatedJavaVms = unsafe extern "system" fn(
    vm_buf: *mut *mut jni::sys::JavaVM,
    buf_len: jint,
    n_vms: *mut jint,
) -> jint;

/// Vanilla creative flight reaches ~11 blocks/s at flyingSpeed == 0.05
/// (terminal velocity is speed / (1 - 0.91) per tick, 20 ticks/s).
const FLY_BPS_PER_UNIT: f32 = 222.0;
const TICK: f64 = 20.0;

#[inline]
fn key_down(vk: u16) -> bool {
    (unsafe { GetAsyncKeyState(vk as i32) }) as u16 & 0x8000 != 0
}

#[inline]
fn clampf(v: f32, lo: f32, hi: f32) -> f32 {
    if v.is_nan() {
        lo
    } else {
        v.max(lo).min(hi)
    }
}

/// Cross-tick state for the movement features (worker thread only).
struct MoveState {
    flight_was: bool,
    saved_flying: bool,
    saved_mayfly: bool,
    saved_fly_speed: f32,
    timer_was: bool,
    fc_was: bool,
    fc_entity: Option<GlobalRef>,
    fc_base: (f64, f64, f64),
    fc_off: (f64, f64, f64),
    fc_saved_vel: (f64, f64, f64),
    fc_last: Instant,
}

impl Default for MoveState {
    fn default() -> Self {
        Self {
            flight_was: false,
            saved_flying: false,
            saved_mayfly: false,
            saved_fly_speed: 0.05,
            timer_was: false,
            fc_was: false,
            fc_entity: None,
            fc_base: (0.0, 0.0, 0.0),
            fc_off: (0.0, 0.0, 0.0),
            fc_saved_vel: (0.0, 0.0, 0.0),
            fc_last: Instant::now(),
        }
    }
}

struct Cache {
    mc: Option<GlobalRef>,
    entity: Option<GlobalRef>,
    vec3: Option<GlobalRef>,
    level_base: Option<GlobalRef>,
    block_pos: Option<GlobalRef>,
    block_state: Option<GlobalRef>,
    blocks: Option<GlobalRef>,
    game_renderer: Option<GlobalRef>,
    camera: Option<GlobalRef>,
    window: Option<GlobalRef>,
    matrix4f: Option<GlobalRef>,
    game_rs: Option<GlobalRef>,
    level_rs: Option<GlobalRef>,
    camera_rs: Option<GlobalRef>,
    window_rs: Option<GlobalRef>,
    client_level: Option<GlobalRef>,
    aabb: Option<GlobalRef>,
    list: Option<GlobalRef>,
    living: Option<GlobalRef>,
    level_chunk: Option<GlobalRef>,
    block_entity: Option<GlobalRef>,
    be_chest: Option<GlobalRef>,
    be_ender: Option<GlobalRef>,
    be_barrel: Option<GlobalRef>,
    map_cls: Option<GlobalRef>,
    collection_cls: Option<GlobalRef>,
    iterator_cls: Option<GlobalRef>,
    vec3i: Option<GlobalRef>,

    // movement
    player_cls: Option<GlobalRef>,
    abilities_cls: Option<GlobalRef>,
    armor_stand: Option<GlobalRef>,
    shared_constants: Option<GlobalRef>,
    world_version: Option<GlobalRef>,
    timer_cls: Option<GlobalRef>,

    instance: Option<JStaticFieldID>,
    player: Option<JFieldID>,
    level: Option<JFieldID>,
    game_renderer_f: Option<JFieldID>,
    on_ground: Option<JFieldID>,
    vx: Option<JFieldID>,
    vy: Option<JFieldID>,
    vz: Option<JFieldID>,
    grs_level: Option<JFieldID>,
    grs_window: Option<JFieldID>,
    lrs_camera: Option<JFieldID>,
    crs_pos: Option<JFieldID>,
    crs_proj: Option<JFieldID>,
    crs_view: Option<JFieldID>,
    crs_init: Option<JFieldID>,
    wrs_w: Option<JFieldID>,
    wrs_h: Option<JFieldID>,
    aabb_min_x: Option<JFieldID>,
    aabb_min_y: Option<JFieldID>,
    aabb_min_z: Option<JFieldID>,
    aabb_max_x: Option<JFieldID>,
    aabb_max_y: Option<JFieldID>,
    aabb_max_z: Option<JFieldID>,

    block_chest: Option<GlobalRef>,
    block_trapped: Option<GlobalRef>,
    block_ender: Option<GlobalRef>,
    block_barrel: Option<GlobalRef>,

    get_delta: Option<JMethodID>,
    set_delta: Option<JMethodID>,
    ent_x: Option<JMethodID>,
    ent_y: Option<JMethodID>,
    ent_z: Option<JMethodID>,
    get_block_state: Option<JMethodID>,
    state_is: Option<JMethodID>,
    pos_ctor: Option<JMethodID>,
    get_window: Option<JMethodID>,
    win_w: Option<JMethodID>,
    win_h: Option<JMethodID>,
    get_camera: Option<JMethodID>,
    cam_pos: Option<JMethodID>,
    cam_xrot: Option<JMethodID>,
    cam_yrot: Option<JMethodID>,
    cam_fov: Option<JMethodID>,
    get_block: Option<JMethodID>,
    get_instance: Option<JStaticMethodID>,
    game_render_state: Option<JMethodID>,
    players: Option<JMethodID>,
    list_size: Option<JMethodID>,
    list_get: Option<JMethodID>,
    set_bb: Option<JMethodID>,
    get_pose: Option<JMethodID>,
    get_dims: Option<JMethodID>,
    dims_make_bb: Option<JMethodID>,
    aabb_inflate: Option<JMethodID>,
    get_health: Option<JMethodID>,
    get_max_health: Option<JMethodID>,
    mat_elem: [Option<JMethodID>; 16],
    has_chunk: Option<JMethodID>,
    get_chunk: Option<JMethodID>,
    get_block_entities: Option<JMethodID>,
    map_values: Option<JMethodID>,
    coll_iterator: Option<JMethodID>,
    iter_has_next: Option<JMethodID>,
    iter_next: Option<JMethodID>,
    be_get_pos: Option<JMethodID>,
    pos_get_x: Option<JMethodID>,
    pos_get_y: Option<JMethodID>,
    pos_get_z: Option<JMethodID>,

    // movement
    abilities: Option<JFieldID>,
    ab_flying: Option<JFieldID>,
    ab_mayfly: Option<JFieldID>,
    ab_fly_speed: Option<JFieldID>,
    ab_set_fly_speed: Option<JMethodID>,
    ab_get_fly_speed: Option<JMethodID>,
    fall_distance: Option<JFieldID>,
    mc_timer: Option<JFieldID>,
    timer_mspt: Option<JFieldID>,
    set_ms_per_tick: Option<JMethodID>,
    set_camera_entity: Option<JMethodID>,
    get_camera_entity: Option<JMethodID>,
    add_fresh_entity: Option<JMethodID>,
    armor_stand_ctor: Option<JMethodID>,
    set_invisible: Option<JMethodID>,
    no_physics: Option<JFieldID>,
    set_pos: Option<JMethodID>,
    set_y_rot: Option<JMethodID>,
    set_x_rot: Option<JMethodID>,
    get_y_rot: Option<JMethodID>,
    get_x_rot: Option<JMethodID>,
    set_old_pos_rot: Option<JMethodID>,
    discard: Option<JMethodID>,
    is_removed: Option<JMethodID>,
    cur_version: Option<JStaticMethodID>,
    version_name: Option<JMethodID>,

    // fastbreak
    game_mode: Option<JFieldID>,
    destroy_delay: Option<JFieldID>,
    continue_destroy: Option<JMethodID>,
    hit_result: Option<JFieldID>,
    block_hit: Option<GlobalRef>,
    get_block_pos: Option<JMethodID>,
    get_direction: Option<JMethodID>,
    fastbreak_ok: bool,

    air_ok: bool,
    esp_ok: bool,
    matrix_ok: bool,
    players_ok: bool,
    hit_ok: bool,
    player_esp_ok: bool,
    chest_be_ok: bool,
    fly_ok: bool,
    nofall_ok: bool,
    timer_ok: bool,
    freecam_ok: bool,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            mc: None,
            entity: None,
            vec3: None,
            level_base: None,
            block_pos: None,
            block_state: None,
            blocks: None,
            game_renderer: None,
            camera: None,
            window: None,
            matrix4f: None,
            game_rs: None,
            level_rs: None,
            camera_rs: None,
            window_rs: None,
            client_level: None,
            aabb: None,
            list: None,
            living: None,
            level_chunk: None,
            block_entity: None,
            be_chest: None,
            be_ender: None,
            be_barrel: None,
            map_cls: None,
            collection_cls: None,
            iterator_cls: None,
            vec3i: None,
            player_cls: None,
            abilities_cls: None,
            armor_stand: None,
            shared_constants: None,
            world_version: None,
            timer_cls: None,
            instance: None,
            player: None,
            level: None,
            game_renderer_f: None,
            on_ground: None,
            vx: None,
            vy: None,
            vz: None,
            grs_level: None,
            grs_window: None,
            lrs_camera: None,
            crs_pos: None,
            crs_proj: None,
            crs_view: None,
            crs_init: None,
            wrs_w: None,
            wrs_h: None,
            aabb_min_x: None,
            aabb_min_y: None,
            aabb_min_z: None,
            aabb_max_x: None,
            aabb_max_y: None,
            aabb_max_z: None,
            block_chest: None,
            block_trapped: None,
            block_ender: None,
            block_barrel: None,
            get_delta: None,
            set_delta: None,
            ent_x: None,
            ent_y: None,
            ent_z: None,
            get_block_state: None,
            state_is: None,
            pos_ctor: None,
            get_window: None,
            win_w: None,
            win_h: None,
            get_camera: None,
            cam_pos: None,
            cam_xrot: None,
            cam_yrot: None,
            cam_fov: None,
            get_block: None,
            get_instance: None,
            game_render_state: None,
            players: None,
            list_size: None,
            list_get: None,
            set_bb: None,
            get_pose: None,
            get_dims: None,
            dims_make_bb: None,
            aabb_inflate: None,
            get_health: None,
            get_max_health: None,
            mat_elem: [None; 16],
            has_chunk: None,
            get_chunk: None,
            get_block_entities: None,
            map_values: None,
            coll_iterator: None,
            iter_has_next: None,
            iter_next: None,
            be_get_pos: None,
            pos_get_x: None,
            pos_get_y: None,
            pos_get_z: None,
            abilities: None,
            ab_flying: None,
            ab_mayfly: None,
            ab_fly_speed: None,
            ab_set_fly_speed: None,
            ab_get_fly_speed: None,
            fall_distance: None,
            mc_timer: None,
            timer_mspt: None,
            set_ms_per_tick: None,
            set_camera_entity: None,
            get_camera_entity: None,
            add_fresh_entity: None,
            armor_stand_ctor: None,
            set_invisible: None,
            no_physics: None,
            set_pos: None,
            set_y_rot: None,
            set_x_rot: None,
            get_y_rot: None,
            get_x_rot: None,
            set_old_pos_rot: None,
            discard: None,
            is_removed: None,
            cur_version: None,
            version_name: None,
            game_mode: None,
            destroy_delay: None,
            continue_destroy: None,
            hit_result: None,
            block_hit: None,
            get_block_pos: None,
            get_direction: None,
            fastbreak_ok: false,
            air_ok: false,
            esp_ok: false,
            matrix_ok: false,
            players_ok: false,
            hit_ok: false,
            player_esp_ok: false,
            chest_be_ok: false,
            fly_ok: false,
            nofall_ok: false,
            timer_ok: false,
            freecam_ok: false,
        }
    }
}

fn clr(env: &mut JNIEnv) {
    match env.exception_check() {
        Ok(true) => {
            let _ = env.exception_clear();
        }
        _ => {}
    }
}

fn as_class_static(g: &GlobalRef) -> &'static JClass<'static> {
    // Safety: GlobalRef lives as long as Cache; these are global class refs.
    unsafe { std::mem::transmute(as_class(g)) }
}

fn as_class<'a>(g: &'a GlobalRef) -> &'a JClass<'a> {
    // Safety: global refs created from jclass remain class refs.
    unsafe { std::mem::transmute::<&JObject<'a>, &JClass<'a>>(g.as_obj()) }
}

fn get_field_id(env: &mut JNIEnv, class: &JClass, name: &str, sig: &str) -> Option<JFieldID> {
    match env.get_field_id(class, name, sig) {
        Ok(id) => Some(id),
        Err(_) => {
            clr(env);
            None
        }
    }
}

fn get_static_field_id(
    env: &mut JNIEnv,
    class: &JClass,
    name: &str,
    sig: &str,
) -> Option<JStaticFieldID> {
    match env.get_static_field_id(class, name, sig) {
        Ok(id) => Some(id),
        Err(_) => {
            clr(env);
            None
        }
    }
}

fn get_method_id(env: &mut JNIEnv, class: &JClass, name: &str, sig: &str) -> Option<JMethodID> {
    match env.get_method_id(class, name, sig) {
        Ok(id) => Some(id),
        Err(_) => {
            clr(env);
            None
        }
    }
}

fn get_static_method_id(
    env: &mut JNIEnv,
    class: &JClass,
    name: &str,
    sig: &str,
) -> Option<JStaticMethodID> {
    match env.get_static_method_id(class, name, sig) {
        Ok(id) => Some(id),
        Err(_) => {
            clr(env);
            None
        }
    }
}

fn global_block(env: &mut JNIEnv, blocks: &GlobalRef, name: &str) -> Option<GlobalRef> {
    let class = as_class(blocks);
    let sigs = [
        "Lnet/minecraft/world/level/block/Block;",
        "Lnet/minecraft/world/level/block/state/BlockBehaviour;",
    ];
    for sig in sigs {
        let id = get_static_field_id(env, class, name, sig);
        let Some(id) = id else { continue };
        let local =
            env.get_static_field_unchecked(class, id, JavaType::Object("java/lang/Object".into()));
        clr(env);
        let Ok(JValueGen::Object(obj)) = local else { continue };
        if obj.is_null() {
            continue;
        }
        if let Ok(g) = env.new_global_ref(&obj) {
            let _ = env.delete_local_ref(obj);
            return Some(g);
        }
    }
    None
}

fn drop_cache(_env: &mut JNIEnv, c: &mut Cache) {
    *c = Cache::default();
}

fn build_cache(env: &mut JNIEnv, jvmti: *mut JvmtiEnv, c: &mut Cache) -> bool {
    c.mc = jvmti::find_loaded(env, jvmti, "net/minecraft/client/Minecraft");
    c.entity = jvmti::find_loaded(env, jvmti, "net/minecraft/world/entity/Entity");
    c.vec3 = jvmti::find_loaded(env, jvmti, "net/minecraft/world/phys/Vec3");
    let (Some(mc), Some(entity), Some(vec3)) = (&c.mc, &c.entity, &c.vec3) else {
        return false;
    };
    let mc_c = as_class_static(mc);
    let ent_c = as_class_static(entity);
    let vec_c = as_class(vec3);

    c.instance = get_static_field_id(env, mc_c, "instance", "Lnet/minecraft/client/Minecraft;");
    c.get_instance =
        get_static_method_id(env, mc_c, "getInstance", "()Lnet/minecraft/client/Minecraft;");
    c.player = get_field_id(env, mc_c, "player", "Lnet/minecraft/client/player/LocalPlayer;");
    c.on_ground = get_field_id(env, ent_c, "onGround", "Z");
    c.get_delta =
        get_method_id(env, ent_c, "getDeltaMovement", "()Lnet/minecraft/world/phys/Vec3;");
    c.set_delta = get_method_id(env, ent_c, "setDeltaMovement", "(DDD)V");
    c.vx = get_field_id(env, vec_c, "x", "D");
    c.vy = get_field_id(env, vec_c, "y", "D");
    c.vz = get_field_id(env, vec_c, "z", "D");

    c.air_ok = (c.instance.is_some() || c.get_instance.is_some())
        && c.player.is_some()
        && c.on_ground.is_some()
        && c.get_delta.is_some()
        && c.set_delta.is_some()
        && c.vx.is_some()
        && c.vz.is_some();

    c.level = get_field_id(
        env,
        mc_c,
        "level",
        "Lnet/minecraft/client/multiplayer/ClientLevel;",
    );
    c.game_renderer_f = get_field_id(
        env,
        mc_c,
        "gameRenderer",
        "Lnet/minecraft/client/renderer/GameRenderer;",
    );
    c.level_base = jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/Level");
    c.block_pos = jvmti::find_loaded(env, jvmti, "net/minecraft/core/BlockPos");
    c.block_state =
        jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/block/state/BlockState");
    c.blocks = jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/block/Blocks");
    c.game_renderer = jvmti::find_loaded(env, jvmti, "net/minecraft/client/renderer/GameRenderer");
    c.camera = jvmti::find_loaded(env, jvmti, "net/minecraft/client/Camera");
    c.window = jvmti::find_loaded(env, jvmti, "com/mojang/blaze3d/platform/Window");
    c.ent_x = get_method_id(env, ent_c, "getX", "()D");
    c.ent_y = get_method_id(env, ent_c, "getY", "()D");
    c.ent_z = get_method_id(env, ent_c, "getZ", "()D");

    if c.level_base.is_some()
        && c.block_pos.is_some()
        && c.block_state.is_some()
        && c.blocks.is_some()
        && c.game_renderer.is_some()
        && c.camera.is_some()
        && c.window.is_some()
        && c.level.is_some()
        && c.game_renderer_f.is_some()
    {
        let level_base = as_class(c.level_base.as_ref().unwrap());
        let block_pos = as_class(c.block_pos.as_ref().unwrap());
        let block_state = as_class(c.block_state.as_ref().unwrap());
        let game_renderer = as_class(c.game_renderer.as_ref().unwrap());
        let camera = as_class(c.camera.as_ref().unwrap());
        let window = as_class(c.window.as_ref().unwrap());

        c.get_block_state = get_method_id(
            env,
            level_base,
            "getBlockState",
            "(Lnet/minecraft/core/BlockPos;)Lnet/minecraft/world/level/block/state/BlockState;",
        );
        c.state_is = get_method_id(
            env,
            block_state,
            "is",
            "(Lnet/minecraft/world/level/block/Block;)Z",
        );
        c.pos_ctor = get_method_id(env, block_pos, "<init>", "(III)V");
        c.get_window =
            get_method_id(env, mc_c, "getWindow", "()Lcom/mojang/blaze3d/platform/Window;");
        c.win_w = get_method_id(env, window, "getWidth", "()I");
        c.win_h = get_method_id(env, window, "getHeight", "()I");
        c.get_camera =
            get_method_id(env, game_renderer, "mainCamera", "()Lnet/minecraft/client/Camera;");
        if c.get_camera.is_none() {
            c.get_camera = get_method_id(
                env,
                game_renderer,
                "getMainCamera",
                "()Lnet/minecraft/client/Camera;",
            );
        }
        c.cam_pos = get_method_id(env, camera, "position", "()Lnet/minecraft/world/phys/Vec3;");
        c.cam_xrot = get_method_id(env, camera, "xRot", "()F");
        c.cam_yrot = get_method_id(env, camera, "yRot", "()F");
        c.cam_fov = get_method_id(env, camera, "getFov", "()F");
        c.get_block = get_method_id(
            env,
            block_state,
            "getBlock",
            "()Lnet/minecraft/world/level/block/Block;",
        );
        if c.get_block.is_none() {
            if let Some(base) = jvmti::find_loaded(
                env,
                jvmti,
                "net/minecraft/world/level/block/state/BlockBehaviour$BlockStateBase",
            ) {
                c.get_block = get_method_id(
                    env,
                    as_class(&base),
                    "getBlock",
                    "()Lnet/minecraft/world/level/block/Block;",
                );
                drop(base);
            }
        }

        let blocks = c.blocks.as_ref().unwrap();
        c.block_chest = global_block(env, blocks, "CHEST");
        c.block_trapped = global_block(env, blocks, "TRAPPED_CHEST");
        c.block_ender = global_block(env, blocks, "ENDER_CHEST");
        c.block_barrel = global_block(env, blocks, "BARREL");

        c.game_rs =
            jvmti::find_loaded(env, jvmti, "net/minecraft/client/renderer/state/GameRenderState");
        c.level_rs = jvmti::find_loaded(
            env,
            jvmti,
            "net/minecraft/client/renderer/state/level/LevelRenderState",
        );
        c.camera_rs = jvmti::find_loaded(
            env,
            jvmti,
            "net/minecraft/client/renderer/state/level/CameraRenderState",
        );
        c.window_rs =
            jvmti::find_loaded(env, jvmti, "net/minecraft/client/renderer/state/WindowRenderState");
        c.matrix4f = jvmti::find_loaded(env, jvmti, "org/joml/Matrix4f");
        c.game_render_state = get_method_id(
            env,
            game_renderer,
            "gameRenderState",
            "()Lnet/minecraft/client/renderer/state/GameRenderState;",
        );

        if c.game_rs.is_some()
            && c.level_rs.is_some()
            && c.camera_rs.is_some()
            && c.matrix4f.is_some()
            && c.game_render_state.is_some()
        {
            let game_rs = as_class(c.game_rs.as_ref().unwrap());
            let level_rs = as_class(c.level_rs.as_ref().unwrap());
            let camera_rs = as_class(c.camera_rs.as_ref().unwrap());
            let matrix4f = as_class(c.matrix4f.as_ref().unwrap());

            c.grs_level = get_field_id(
                env,
                game_rs,
                "levelRenderState",
                "Lnet/minecraft/client/renderer/state/level/LevelRenderState;",
            );
            c.grs_window = get_field_id(
                env,
                game_rs,
                "windowRenderState",
                "Lnet/minecraft/client/renderer/state/WindowRenderState;",
            );
            c.lrs_camera = get_field_id(
                env,
                level_rs,
                "cameraRenderState",
                "Lnet/minecraft/client/renderer/state/level/CameraRenderState;",
            );
            c.crs_pos = get_field_id(env, camera_rs, "pos", "Lnet/minecraft/world/phys/Vec3;");
            c.crs_proj = get_field_id(env, camera_rs, "projectionMatrix", "Lorg/joml/Matrix4f;");
            c.crs_view = get_field_id(env, camera_rs, "viewRotationMatrix", "Lorg/joml/Matrix4f;");
            c.crs_init = get_field_id(env, camera_rs, "initialized", "Z");
            if let Some(window_rs) = c.window_rs.as_ref() {
                let wrs = as_class(window_rs);
                c.wrs_w = get_field_id(env, wrs, "width", "I");
                c.wrs_h = get_field_id(env, wrs, "height", "I");
            }
            let elems = [
                "m00", "m01", "m02", "m03", "m10", "m11", "m12", "m13", "m20", "m21", "m22",
                "m23", "m30", "m31", "m32", "m33",
            ];
            let mut all = true;
            for (i, name) in elems.iter().enumerate() {
                c.mat_elem[i] = get_method_id(env, matrix4f, name, "()F");
                if c.mat_elem[i].is_none() {
                    all = false;
                }
            }
            c.matrix_ok = all
                && c.grs_level.is_some()
                && c.lrs_camera.is_some()
                && c.crs_pos.is_some()
                && c.crs_proj.is_some()
                && c.crs_view.is_some()
                && c.crs_init.is_some();
        }

        c.esp_ok = c.get_block_state.is_some()
            && c.pos_ctor.is_some()
            && c.get_window.is_some()
            && c.win_w.is_some()
            && c.win_h.is_some()
            && c.get_camera.is_some()
            && c.cam_pos.is_some()
            && c.cam_xrot.is_some()
            && c.cam_yrot.is_some()
            && c.block_chest.is_some()
            && c.ent_x.is_some()
            && c.ent_y.is_some()
            && c.ent_z.is_some()
            && c.vy.is_some()
            && (c.state_is.is_some() || c.get_block.is_some());

        if !c.esp_ok {
            log_info(&format!(
                "esp fail cam={} pos={} win={} gbs={} blk={} getB={}",
                c.get_camera.is_some() as u8,
                c.cam_pos.is_some() as u8,
                c.get_window.is_some() as u8,
                c.get_block_state.is_some() as u8,
                c.block_chest.is_some() as u8,
                c.get_block.is_some() as u8
            ));
        } else {
            log_info(if c.matrix_ok {
                "esp ok + matrix w2s"
            } else {
                "esp ok + manual w2s"
            });
        }
    }

    c.client_level = jvmti::find_loaded(env, jvmti, "net/minecraft/client/multiplayer/ClientLevel");
    c.aabb = jvmti::find_loaded(env, jvmti, "net/minecraft/world/phys/AABB");
    if let Ok(local_list) = env.find_class("java/util/List") {
        clr(env);
        c.list = env.new_global_ref(&local_list).ok();
        let _ = env.delete_local_ref(local_list);
    } else {
        clr(env);
    }
    c.set_bb = get_method_id(
        env,
        ent_c,
        "setBoundingBox",
        "(Lnet/minecraft/world/phys/AABB;)V",
    );
    c.get_pose = get_method_id(env, ent_c, "getPose", "()Lnet/minecraft/world/entity/Pose;");
    c.get_dims = get_method_id(
        env,
        ent_c,
        "getDimensions",
        "(Lnet/minecraft/world/entity/Pose;)Lnet/minecraft/world/entity/EntityDimensions;",
    );
    if let Some(dims) = jvmti::find_loaded(env, jvmti, "net/minecraft/world/entity/EntityDimensions")
    {
        c.dims_make_bb = get_method_id(
            env,
            as_class(&dims),
            "makeBoundingBox",
            "(DDD)Lnet/minecraft/world/phys/AABB;",
        );
        drop(dims);
    }
    if let Some(cl) = c.client_level.as_ref() {
        c.players = get_method_id(env, as_class(cl), "players", "()Ljava/util/List;");
    }
    if let Some(list) = c.list.as_ref() {
        let lc = as_class(list);
        c.list_size = get_method_id(env, lc, "size", "()I");
        c.list_get = get_method_id(env, lc, "get", "(I)Ljava/lang/Object;");
    }
    if let Some(aabb) = c.aabb.as_ref() {
        let ac = as_class(aabb);
        c.aabb_inflate = get_method_id(env, ac, "inflate", "(D)Lnet/minecraft/world/phys/AABB;");
        c.aabb_min_x = get_field_id(env, ac, "minX", "D");
        c.aabb_min_y = get_field_id(env, ac, "minY", "D");
        c.aabb_min_z = get_field_id(env, ac, "minZ", "D");
        c.aabb_max_x = get_field_id(env, ac, "maxX", "D");
        c.aabb_max_y = get_field_id(env, ac, "maxY", "D");
        c.aabb_max_z = get_field_id(env, ac, "maxZ", "D");
    }
    c.living = jvmti::find_loaded(env, jvmti, "net/minecraft/world/entity/LivingEntity");
    if let Some(living) = c.living.as_ref() {
        let lc = as_class(living);
        c.get_health = get_method_id(env, lc, "getHealth", "()F");
        c.get_max_health = get_method_id(env, lc, "getMaxHealth", "()F");
    }

    c.players_ok = c.client_level.is_some()
        && c.list.is_some()
        && c.players.is_some()
        && c.list_size.is_some()
        && c.list_get.is_some()
        && c.get_pose.is_some()
        && c.get_dims.is_some()
        && c.dims_make_bb.is_some()
        && c.ent_x.is_some()
        && c.ent_y.is_some()
        && c.ent_z.is_some()
        && c.level.is_some();
    c.hit_ok = c.players_ok && c.aabb.is_some() && c.set_bb.is_some() && c.aabb_inflate.is_some();
    c.player_esp_ok = c.players_ok
        && c.esp_ok
        && c.aabb.is_some()
        && c.aabb_min_x.is_some()
        && c.aabb_min_y.is_some()
        && c.aabb_min_z.is_some()
        && c.aabb_max_x.is_some()
        && c.aabb_max_y.is_some()
        && c.aabb_max_z.is_some()
        && c.get_health.is_some()
        && c.get_max_health.is_some();

    c.level_chunk = jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/chunk/LevelChunk");
    c.block_entity =
        jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/block/entity/BlockEntity");
    c.be_chest =
        jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/block/entity/ChestBlockEntity");
    c.be_ender = jvmti::find_loaded(
        env,
        jvmti,
        "net/minecraft/world/level/block/entity/EnderChestBlockEntity",
    );
    c.be_barrel =
        jvmti::find_loaded(env, jvmti, "net/minecraft/world/level/block/entity/BarrelBlockEntity");
    c.vec3i = jvmti::find_loaded(env, jvmti, "net/minecraft/core/Vec3i");
    if let Ok(local) = env.find_class("java/util/Map") {
        clr(env);
        c.map_cls = env.new_global_ref(&local).ok();
        let _ = env.delete_local_ref(local);
    } else {
        clr(env);
    }
    if let Ok(local) = env.find_class("java/util/Collection") {
        clr(env);
        c.collection_cls = env.new_global_ref(&local).ok();
        let _ = env.delete_local_ref(local);
    } else {
        clr(env);
    }
    if let Ok(local) = env.find_class("java/util/Iterator") {
        clr(env);
        c.iterator_cls = env.new_global_ref(&local).ok();
        let _ = env.delete_local_ref(local);
    } else {
        clr(env);
    }

    if let Some(level_base) = c.level_base.as_ref() {
        let lb = as_class(level_base);
        c.has_chunk = get_method_id(env, lb, "hasChunk", "(II)Z");
        c.get_chunk = get_method_id(
            env,
            lb,
            "getChunk",
            "(II)Lnet/minecraft/world/level/chunk/LevelChunk;",
        );
        c.add_fresh_entity = get_method_id(
            env,
            lb,
            "addFreshEntity",
            "(Lnet/minecraft/world/entity/Entity;)Z",
        );
    }
    if let Some(lc) = c.level_chunk.as_ref() {
        c.get_block_entities =
            get_method_id(env, as_class(lc), "getBlockEntities", "()Ljava/util/Map;");
    }
    if let Some(map) = c.map_cls.as_ref() {
        c.map_values = get_method_id(env, as_class(map), "values", "()Ljava/util/Collection;");
    }
    if let Some(col) = c.collection_cls.as_ref() {
        c.coll_iterator = get_method_id(env, as_class(col), "iterator", "()Ljava/util/Iterator;");
    }
    if let Some(it) = c.iterator_cls.as_ref() {
        let ic = as_class(it);
        c.iter_has_next = get_method_id(env, ic, "hasNext", "()Z");
        c.iter_next = get_method_id(env, ic, "next", "()Ljava/lang/Object;");
    }
    if let Some(be) = c.block_entity.as_ref() {
        c.be_get_pos = get_method_id(
            env,
            as_class(be),
            "getBlockPos",
            "()Lnet/minecraft/core/BlockPos;",
        );
    }
    let pos_cls = c.vec3i.as_ref().or(c.block_pos.as_ref()).map(|g| as_class(g));
    if let Some(pc) = pos_cls {
        c.pos_get_x = get_method_id(env, pc, "getX", "()I");
        c.pos_get_y = get_method_id(env, pc, "getY", "()I");
        c.pos_get_z = get_method_id(env, pc, "getZ", "()I");
    }

    c.chest_be_ok = c.esp_ok
        && c.has_chunk.is_some()
        && c.get_chunk.is_some()
        && c.get_block_entities.is_some()
        && c.map_values.is_some()
        && c.coll_iterator.is_some()
        && c.iter_has_next.is_some()
        && c.iter_next.is_some()
        && c.be_get_pos.is_some()
        && c.pos_get_x.is_some()
        && c.pos_get_y.is_some()
        && c.pos_get_z.is_some()
        && (c.be_chest.is_some() || c.be_ender.is_some() || c.be_barrel.is_some());

    if c.chest_be_ok {
        log_info("chest esp: block-entity path");
    } else {
        log_info("chest esp: slow block-scan fallback");
    }

    build_move_cache(env, jvmti, c, mc_c, ent_c);

    c.air_ok
}

/// Resolve everything the movement features need. Missing pieces only disable
/// their own feature (flags stay false) — the worker keeps running.
fn build_move_cache(
    env: &mut JNIEnv,
    jvmti: *mut JvmtiEnv,
    c: &mut Cache,
    mc_c: &JClass,
    ent_c: &JClass,
) {
    c.fall_distance = get_field_id(env, ent_c, "fallDistance", "F");
    c.set_pos = get_method_id(env, ent_c, "setPos", "(DDD)V");
    c.set_y_rot = get_method_id(env, ent_c, "setYRot", "(F)V");
    c.set_x_rot = get_method_id(env, ent_c, "setXRot", "(F)V");
    c.get_y_rot = get_method_id(env, ent_c, "getYRot", "()F");
    c.get_x_rot = get_method_id(env, ent_c, "getXRot", "()F");
    c.set_old_pos_rot = get_method_id(env, ent_c, "setOldPosAndRot", "()V");
    c.discard = get_method_id(env, ent_c, "discard", "()V");
    c.is_removed = get_method_id(env, ent_c, "isRemoved", "()Z");
    c.set_invisible = get_method_id(env, ent_c, "setInvisible", "(Z)V");
    c.no_physics = get_field_id(env, ent_c, "noPhysics", "Z");

    c.nofall_ok = c.on_ground.is_some() && c.fall_distance.is_some() && c.get_delta.is_some();

    c.player_cls = jvmti::find_loaded(env, jvmti, "net/minecraft/world/entity/player/Player");
    if let Some(pc) = c.player_cls.as_ref() {
        let pc = as_class(pc);
        c.abilities = get_field_id(
            env,
            pc,
            "abilities",
            "Lnet/minecraft/world/entity/player/Abilities;",
        );
        c.abilities_cls =
            jvmti::find_loaded(env, jvmti, "net/minecraft/world/entity/player/Abilities");
        if let Some(ac) = c.abilities_cls.as_ref() {
            let ac = as_class(ac);
            c.ab_flying = get_field_id(env, ac, "flying", "Z");
            c.ab_mayfly = get_field_id(env, ac, "mayfly", "Z");
            c.ab_fly_speed = get_field_id(env, ac, "flyingSpeed", "F");
            c.ab_set_fly_speed = get_method_id(env, ac, "setFlyingSpeed", "(F)V");
            c.ab_get_fly_speed = get_method_id(env, ac, "getFlyingSpeed", "()F");
        }
    }
    c.fly_ok = c.abilities.is_some()
        && c.ab_flying.is_some()
        && c.ab_mayfly.is_some()
        && c.ab_set_fly_speed.is_some()
        && c.get_delta.is_some()
        && c.set_delta.is_some()
        && c.vx.is_some()
        && c.vy.is_some()
        && c.vz.is_some();

    c.mc_timer = get_field_id(env, mc_c, "timer", "Lnet/minecraft/client/Timer;");
    c.timer_cls = jvmti::find_loaded(env, jvmti, "net/minecraft/client/Timer");
    if let Some(tc) = c.timer_cls.as_ref() {
        c.timer_mspt = get_field_id(env, as_class(tc), "msPerTick", "F");
    }
    c.set_ms_per_tick = get_method_id(env, mc_c, "setMsPerTick", "(F)V");
    c.timer_ok = c.set_ms_per_tick.is_some() || (c.mc_timer.is_some() && c.timer_mspt.is_some());

    c.game_mode = get_field_id(
        env,
        mc_c,
        "gameMode",
        "Lnet/minecraft/client/multiplayer/MultiPlayerGameMode;",
    );
    c.hit_result = get_field_id(env, mc_c, "hitResult", "Lnet/minecraft/world/phys/HitResult;");
    let gm_cls = jvmti::find_loaded(env, jvmti, "net/minecraft/client/multiplayer/MultiPlayerGameMode");
    c.block_hit = jvmti::find_loaded(env, jvmti, "net/minecraft/world/phys/BlockHitResult");
    if let Some(gm) = gm_cls {
        let gmc = as_class(&gm);
        c.destroy_delay = get_field_id(env, gmc, "destroyDelay", "I");
        c.continue_destroy = get_method_id(
            env,
            gmc,
            "continueDestroyBlock",
            "(Lnet/minecraft/core/BlockPos;Lnet/minecraft/core/Direction;)Z",
        );
        drop(gm);
    }
    if let Some(bh) = c.block_hit.as_ref() {
        let bhc = as_class(bh);
        c.get_block_pos = get_method_id(env, bhc, "getBlockPos", "()Lnet/minecraft/core/BlockPos;");
        c.get_direction = get_method_id(env, bhc, "getDirection", "()Lnet/minecraft/core/Direction;");
    }
    c.fastbreak_ok = c.game_mode.is_some()
        && c.hit_result.is_some()
        && c.block_hit.is_some()
        && c.destroy_delay.is_some()
        && c.continue_destroy.is_some()
        && c.get_block_pos.is_some()
        && c.get_direction.is_some();

    c.set_camera_entity = get_method_id(
        env,
        mc_c,
        "setCameraEntity",
        "(Lnet/minecraft/world/entity/Entity;)V",
    );
    c.get_camera_entity =
        get_method_id(env, mc_c, "getCameraEntity", "()Lnet/minecraft/world/entity/Entity;");
    c.armor_stand =
        jvmti::find_loaded(env, jvmti, "net/minecraft/world/entity/decoration/ArmorStand");
    if let Some(asg) = c.armor_stand.as_ref() {
        c.armor_stand_ctor = get_method_id(
            env,
            as_class(asg),
            "<init>",
            "(Lnet/minecraft/world/level/Level;DDD)V",
        );
    }
    c.freecam_ok = c.set_camera_entity.is_some()
        && c.armor_stand.is_some()
        && c.armor_stand_ctor.is_some()
        && c.add_fresh_entity.is_some()
        && c.level.is_some()
        && c.set_pos.is_some()
        && c.get_y_rot.is_some()
        && c.set_y_rot.is_some()
        && c.set_x_rot.is_some();

    c.shared_constants = jvmti::find_loaded(env, jvmti, "net/minecraft/SharedConstants");
    c.world_version = jvmti::find_loaded(env, jvmti, "net/minecraft/WorldVersion");
    if let (Some(sc), Some(wv)) = (c.shared_constants.as_ref(), c.world_version.as_ref()) {
        c.cur_version = get_static_method_id(
            env,
            as_class(sc),
            "getCurrentVersion",
            "()Lnet/minecraft/WorldVersion;",
        );
        c.version_name = get_method_id(env, as_class(wv), "getName", "()Ljava/lang/String;");
    }

    log_info(&format!(
        "move: fly={} nofall={} timer={} freecam={} fastbreak={}",
        c.fly_ok as u8, c.nofall_ok as u8, c.timer_ok as u8, c.freecam_ok as u8, c.fastbreak_ok as u8
    ));
}

unsafe fn call_object(
    env: &mut JNIEnv,
    obj: &JObject,
    mid: JMethodID,
    args: &[jvalue],
) -> Option<JObject<'static>> {
    let r = env.call_method_unchecked(obj, mid, ReturnType::Object, args);
    clr(env);
    match r {
        Ok(JValueGen::Object(o)) if !o.is_null() => {
            Some(std::mem::transmute::<JObject<'_>, JObject<'static>>(o))
        }
        _ => None,
    }
}

unsafe fn call_static_object(
    env: &mut JNIEnv,
    cls: &JClass,
    mid: JStaticMethodID,
    args: &[jvalue],
) -> Option<JObject<'static>> {
    let r = env.call_static_method_unchecked(cls, mid, ReturnType::Object, args);
    clr(env);
    match r {
        Ok(JValueGen::Object(o)) if !o.is_null() => {
            Some(std::mem::transmute::<JObject<'_>, JObject<'static>>(o))
        }
        _ => None,
    }
}

unsafe fn call_double(env: &mut JNIEnv, obj: &JObject, mid: JMethodID) -> f64 {
    let r = env.call_method_unchecked(obj, mid, ReturnType::Primitive(Primitive::Double), &[]);
    clr(env);
    match r {
        Ok(JValueGen::Double(d)) => d,
        _ => 0.0,
    }
}

unsafe fn call_float(env: &mut JNIEnv, obj: &JObject, mid: JMethodID) -> f32 {
    let r = env.call_method_unchecked(obj, mid, ReturnType::Primitive(Primitive::Float), &[]);
    clr(env);
    match r {
        Ok(JValueGen::Float(f)) => f,
        _ => 0.0,
    }
}

unsafe fn call_int(env: &mut JNIEnv, obj: &JObject, mid: JMethodID) -> i32 {
    let r = env.call_method_unchecked(obj, mid, ReturnType::Primitive(Primitive::Int), &[]);
    clr(env);
    match r {
        Ok(JValueGen::Int(i)) => i,
        _ => 0,
    }
}

unsafe fn call_bool(env: &mut JNIEnv, obj: &JObject, mid: JMethodID, args: &[jvalue]) -> bool {
    let r = env.call_method_unchecked(obj, mid, ReturnType::Primitive(Primitive::Boolean), args);
    clr(env);
    match r {
        Ok(JValueGen::Bool(b)) => b != 0,
        _ => false,
    }
}

unsafe fn call_void(env: &mut JNIEnv, obj: &JObject, mid: JMethodID, args: &[jvalue]) {
    let _ = env.call_method_unchecked(obj, mid, ReturnType::Primitive(Primitive::Void), args);
    clr(env);
}

unsafe fn get_object_field(
    env: &mut JNIEnv,
    obj: &JObject,
    fid: JFieldID,
) -> Option<JObject<'static>> {
    let r = env.get_field_unchecked(obj, fid, ReturnType::Object);
    clr(env);
    match r {
        Ok(JValueGen::Object(o)) if !o.is_null() => {
            Some(std::mem::transmute::<JObject<'_>, JObject<'static>>(o))
        }
        _ => None,
    }
}

unsafe fn get_double_field(env: &mut JNIEnv, obj: &JObject, fid: JFieldID) -> f64 {
    let r = env.get_field_unchecked(obj, fid, ReturnType::Primitive(Primitive::Double));
    clr(env);
    match r {
        Ok(JValueGen::Double(d)) => d,
        _ => 0.0,
    }
}

unsafe fn get_bool_field(env: &mut JNIEnv, obj: &JObject, fid: JFieldID) -> bool {
    let r = env.get_field_unchecked(obj, fid, ReturnType::Primitive(Primitive::Boolean));
    clr(env);
    match r {
        Ok(JValueGen::Bool(b)) => b != 0,
        _ => false,
    }
}

unsafe fn get_int_field(env: &mut JNIEnv, obj: &JObject, fid: JFieldID) -> i32 {
    let r = env.get_field_unchecked(obj, fid, ReturnType::Primitive(Primitive::Int));
    clr(env);
    match r {
        Ok(JValueGen::Int(i)) => i,
        _ => 0,
    }
}

unsafe fn set_bool_field(env: &mut JNIEnv, obj: &JObject, fid: JFieldID, v: bool) {
    let _ = env.set_field_unchecked(obj, fid, JValue::Bool(v as u8));
    clr(env);
}

unsafe fn set_int_field(env: &mut JNIEnv, obj: &JObject, fid: JFieldID, v: i32) {
    let _ = env.set_field_unchecked(obj, fid, JValue::Int(v));
    clr(env);
}

unsafe fn set_float_field(env: &mut JNIEnv, obj: &JObject, fid: JFieldID, v: f32) {
    let _ = env.set_field_unchecked(obj, fid, JValue::Float(v));
    clr(env);
}

fn read_mat4(env: &mut JNIEnv, mat: &JObject, c: &Cache) -> Option<Mat4> {
    let mut out = Mat4::default();
    for i in 0..16 {
        let mid = c.mat_elem[i]?;
        out.m[i] = unsafe { call_float(env, mat, mid) };
    }
    Some(out)
}

fn acquire_esp_cam(env: &mut JNIEnv, mc: &JObject, c: &Cache, shared: *mut SinkyShared) -> EspCam {
    let mut cam = EspCam {
        fov: 70.0,
        ..EspCam::default()
    };
    if !c.esp_ok {
        return cam;
    }
    let renderer = unsafe { get_object_field(env, mc, c.game_renderer_f.unwrap()) };
    let Some(renderer) = renderer else {
        return cam;
    };

    if c.matrix_ok {
        let grs = unsafe { call_object(env, &renderer, c.game_render_state.unwrap(), &[]) };
        let lrs = grs
            .as_ref()
            .and_then(|g| unsafe { get_object_field(env, g, c.grs_level.unwrap()) });
        let crs = lrs
            .as_ref()
            .and_then(|l| unsafe { get_object_field(env, l, c.lrs_camera.unwrap()) });
        if let Some(crs) = crs.as_ref() {
            if unsafe { get_bool_field(env, crs, c.crs_init.unwrap()) } {
                let pos = unsafe { get_object_field(env, crs, c.crs_pos.unwrap()) };
                let pm = unsafe { get_object_field(env, crs, c.crs_proj.unwrap()) };
                let vm = unsafe { get_object_field(env, crs, c.crs_view.unwrap()) };
                if let (Some(pos), Some(pm), Some(vm)) = (&pos, &pm, &vm) {
                    if let (Some(view), Some(proj)) = (read_mat4(env, vm, c), read_mat4(env, pm, c)) {
                        cam.view = view;
                        cam.proj = proj;
                        cam.cx = unsafe { get_double_field(env, pos, c.vx.unwrap()) };
                        cam.cy = unsafe { get_double_field(env, pos, c.vy.unwrap()) };
                        cam.cz = unsafe { get_double_field(env, pos, c.vz.unwrap()) };
                        cam.use_matrix = true;
                    }
                }
                if c.grs_window.is_some() {
                    if let Some(grs) = grs.as_ref() {
                        if let Some(wrs) =
                            unsafe { get_object_field(env, grs, c.grs_window.unwrap()) }
                        {
                            if c.wrs_w.is_some() && c.wrs_h.is_some() {
                                cam.width = unsafe { get_int_field(env, &wrs, c.wrs_w.unwrap()) };
                                cam.height = unsafe { get_int_field(env, &wrs, c.wrs_h.unwrap()) };
                            }
                            let _ = env.delete_local_ref(wrs);
                        }
                    }
                }
                if let Some(o) = pos {
                    let _ = env.delete_local_ref(o);
                }
                if let Some(o) = pm {
                    let _ = env.delete_local_ref(o);
                }
                if let Some(o) = vm {
                    let _ = env.delete_local_ref(o);
                }
            }
        }
        if let Some(o) = crs {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = lrs {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = grs {
            let _ = env.delete_local_ref(o);
        }
    }

    let camera = unsafe { call_object(env, &renderer, c.get_camera.unwrap(), &[]) };
    let window = unsafe { call_object(env, mc, c.get_window.unwrap(), &[]) };
    let cam_pos = camera
        .as_ref()
        .and_then(|cam| unsafe { call_object(env, cam, c.cam_pos.unwrap(), &[]) });

    if !cam.use_matrix {
        if camera.is_none() || window.is_none() || cam_pos.is_none() {
            if let Some(o) = cam_pos {
                let _ = env.delete_local_ref(o);
            }
            if let Some(o) = camera {
                let _ = env.delete_local_ref(o);
            }
            if let Some(o) = window {
                let _ = env.delete_local_ref(o);
            }
            let _ = env.delete_local_ref(renderer);
            return cam;
        }
        let cam_pos_r = cam_pos.as_ref().unwrap();
        let camera_r = camera.as_ref().unwrap();
        cam.cx = unsafe { get_double_field(env, cam_pos_r, c.vx.unwrap()) };
        cam.cy = unsafe { get_double_field(env, cam_pos_r, c.vy.unwrap()) };
        cam.cz = unsafe { get_double_field(env, cam_pos_r, c.vz.unwrap()) };
        cam.yaw = unsafe { call_float(env, camera_r, c.cam_yrot.unwrap()) };
        cam.pitch = unsafe { call_float(env, camera_r, c.cam_xrot.unwrap()) };
        if let Some(fov_m) = c.cam_fov {
            cam.fov = unsafe { call_float(env, camera_r, fov_m) };
            if cam.fov < 10.0 || cam.fov > 170.0 {
                cam.fov = 70.0;
            }
        }
    }

    if (cam.width <= 0 || cam.height <= 0) && window.is_some() {
        let w = window.as_ref().unwrap();
        cam.width = unsafe { call_int(env, w, c.win_w.unwrap()) };
        cam.height = unsafe { call_int(env, w, c.win_h.unwrap()) };
    }

    if let Some(o) = cam_pos {
        let _ = env.delete_local_ref(o);
    }
    if let Some(o) = camera {
        let _ = env.delete_local_ref(o);
    }
    if let Some(o) = window {
        let _ = env.delete_local_ref(o);
    }
    let _ = env.delete_local_ref(renderer);

    cam.ok = cam.width > 0 && cam.height > 0;
    if cam.ok && !shared.is_null() {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).fb_w), cam.width);
            packed_write(ptr::addr_of_mut!((*shared).fb_h), cam.height);
        }
    }
    cam
}

fn aabb_to_screen(
    env: &mut JNIEnv,
    box_: &JObject,
    cam: &EspCam,
    c: &Cache,
) -> Option<(f32, f32, f32, f32)> {
    let xs = [
        unsafe { get_double_field(env, box_, c.aabb_min_x.unwrap()) },
        unsafe { get_double_field(env, box_, c.aabb_max_x.unwrap()) },
    ];
    let ys = [
        unsafe { get_double_field(env, box_, c.aabb_min_y.unwrap()) },
        unsafe { get_double_field(env, box_, c.aabb_max_y.unwrap()) },
    ];
    let zs = [
        unsafe { get_double_field(env, box_, c.aabb_min_z.unwrap()) },
        unsafe { get_double_field(env, box_, c.aabb_max_z.unwrap()) },
    ];
    w2s::aabb_corners_to_screen(xs, ys, zs, cam)
}

fn is_storage(env: &mut JNIEnv, state: &JObject, c: &Cache) -> bool {
    if let Some(get_block) = c.get_block {
        if let Some(blk) = unsafe { call_object(env, state, get_block, &[]) } {
            let hit = [
                c.block_chest.as_ref(),
                c.block_trapped.as_ref(),
                c.block_ender.as_ref(),
                c.block_barrel.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|b| env.is_same_object(&blk, b.as_obj()).unwrap_or(false));
            let _ = env.delete_local_ref(blk);
            if hit {
                return true;
            }
        }
    }
    let Some(state_is) = c.state_is else {
        return false;
    };
    let check = |env: &mut JNIEnv, block: Option<&GlobalRef>| -> bool {
        let Some(block) = block else { return false };
        let arg = jvalue {
            l: block.as_raw(),
        };
        unsafe { call_bool(env, state, state_is, &[arg]) }
    };
    check(env, c.block_chest.as_ref())
        || check(env, c.block_trapped.as_ref())
        || check(env, c.block_ender.as_ref())
        || check(env, c.block_barrel.as_ref())
}

// ---------------------------------------------------------------- movement ---

fn set_body_velocity(env: &mut JNIEnv, player: &JObject, c: &Cache, x: f64, y: f64, z: f64) {
    let Some(setter) = c.set_delta else { return };
    let args = [
        JValue::Double(x).as_jni(),
        JValue::Double(y).as_jni(),
        JValue::Double(z).as_jni(),
    ];
    unsafe { call_void(env, player, setter, &args) };
}

fn read_body_velocity(env: &mut JNIEnv, player: &JObject, c: &Cache) -> (f64, f64, f64) {
    let (Some(getter), Some(vx), Some(vy), Some(vz)) = (c.get_delta, c.vx, c.vy, c.vz) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(vel) = (unsafe { call_object(env, player, getter, &[]) }) else {
        return (0.0, 0.0, 0.0);
    };
    let out = unsafe {
        (
            get_double_field(env, &vel, vx),
            get_double_field(env, &vel, vy),
            get_double_field(env, &vel, vz),
        )
    };
    let _ = env.delete_local_ref(vel);
    out
}

fn restore_abilities(env: &mut JNIEnv, player: &JObject, c: &Cache, st: &mut MoveState) {
    let (Some(ab_f), Some(flying), Some(mayfly)) = (c.abilities, c.ab_flying, c.ab_mayfly) else {
        return;
    };
    let Some(ab) = (unsafe { get_object_field(env, player, ab_f) }) else {
        return;
    };
    unsafe {
        set_bool_field(env, &ab, flying, st.saved_flying);
        set_bool_field(env, &ab, mayfly, st.saved_mayfly);
        if let Some(setter) = c.ab_set_fly_speed {
            call_void(
                env,
                &ab,
                setter,
                &[JValue::Float(st.saved_fly_speed).as_jni()],
            );
        }
    }
    let _ = env.delete_local_ref(ab);
}

/// Vanilla creative flight: abilities.flying + setFlyingSpeed. No gravity, real
/// collisions, real friction — the game does the physics, we only set the speeds.
fn flight_tick(
    env: &mut JNIEnv,
    player: &JObject,
    c: &Cache,
    shared: *mut SinkyShared,
    st: &mut MoveState,
) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_flight)) } != 0;
    if !enable {
        if st.flight_was {
            restore_abilities(env, player, c, st);
            st.flight_was = false;
            log_info("flight off (restored)");
        }
        return;
    }
    if !c.fly_ok {
        return;
    }
    let (Some(ab_f), Some(flying), Some(mayfly), Some(setter)) =
        (c.abilities, c.ab_flying, c.ab_mayfly, c.ab_set_fly_speed)
    else {
        return;
    };
    let Some(ab) = (unsafe { get_object_field(env, player, ab_f) }) else {
        return;
    };

    if !st.flight_was {
        st.saved_flying = unsafe { get_bool_field(env, &ab, flying) };
        st.saved_mayfly = unsafe { get_bool_field(env, &ab, mayfly) };
        st.saved_fly_speed = match c.ab_get_fly_speed {
            Some(g) => unsafe { call_float(env, &ab, g) },
            None => 0.05,
        };
        st.flight_was = true;
        log_info("flight on");
    }

    unsafe {
        set_bool_field(env, &ab, mayfly, true);
        set_bool_field(env, &ab, flying, true);
    }

    let bps = clampf(
        unsafe { packed_read(ptr::addr_of!((*shared).flight_hspeed)) },
        0.5,
        40.0,
    );
    let fly_speed = bps / FLY_BPS_PER_UNIT;
    unsafe { call_void(env, &ab, setter, &[JValue::Float(fly_speed).as_jni()]) };
    let _ = env.delete_local_ref(ab);

    // Vertical: own the Y axis, hover when idle.
    let vs = clampf(
        unsafe { packed_read(ptr::addr_of!((*shared).flight_vspeed)) },
        0.1,
        2.0,
    ) as f64
        / TICK;
    let (vx, _, vz) = read_body_velocity(env, player, c);
    let vy = if key_down(VK_SPACE.0) {
        vs
    } else if key_down(VK_SHIFT.0) {
        -vs
    } else {
        0.0
    };
    set_body_velocity(env, player, c, vx, vy, vz);
}

/// Spoof onGround while descending; the flag rides along in the movement packet,
/// so a vanilla server also resets its fall distance.
fn nofall_tick(env: &mut JNIEnv, player: &JObject, c: &Cache, shared: *mut SinkyShared) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_nofall)) } != 0;
    if !enable || !c.nofall_ok {
        return;
    }
    let (Some(ground), Some(fall)) = (c.on_ground, c.fall_distance) else {
        return;
    };
    if unsafe { get_bool_field(env, player, ground) } {
        return;
    }
    let (_, vy, _) = read_body_velocity(env, player, c);
    if vy >= -0.08 {
        return;
    }
    unsafe {
        set_bool_field(env, player, ground, true);
        set_float_field(env, player, fall, 0.0);
    }
}

fn apply_ms_per_tick(env: &mut JNIEnv, mc: &JObject, c: &Cache, ms: f32) -> bool {
    if let Some(setter) = c.set_ms_per_tick {
        unsafe { call_void(env, mc, setter, &[JValue::Float(ms).as_jni()]) };
        return true;
    }
    let (Some(timer_f), Some(mspt)) = (c.mc_timer, c.timer_mspt) else {
        return false;
    };
    let Some(timer) = (unsafe { get_object_field(env, mc, timer_f) }) else {
        return false;
    };
    unsafe { set_float_field(env, &timer, mspt, ms) };
    let _ = env.delete_local_ref(timer);
    true
}

fn timer_tick(
    env: &mut JNIEnv,
    mc: &JObject,
    c: &Cache,
    shared: *mut SinkyShared,
    st: &mut MoveState,
) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_timer)) } != 0;
    if !enable {
        if st.timer_was {
            apply_ms_per_tick(env, mc, c, 50.0);
            st.timer_was = false;
        }
        return;
    }
    if !c.timer_ok {
        return;
    }
    let speed = clampf(
        unsafe { packed_read(ptr::addr_of!((*shared).timer_speed)) },
        0.5,
        2.0,
    );
    if apply_ms_per_tick(env, mc, c, 50.0 / speed) {
        st.timer_was = true;
    }
}

fn freecam_spawn(
    env: &mut JNIEnv,
    mc: &JObject,
    player: &JObject,
    c: &Cache,
    st: &mut MoveState,
) -> bool {
    let (Some(level_f), Some(ctor), Some(cls), Some(add)) = (
        c.level,
        c.armor_stand_ctor,
        c.armor_stand.as_ref(),
        c.add_fresh_entity,
    ) else {
        return false;
    };
    let Some(level) = (unsafe { get_object_field(env, mc, level_f) }) else {
        return false;
    };
    let x = unsafe { call_double(env, player, c.ent_x.unwrap()) };
    let y = unsafe { call_double(env, player, c.ent_y.unwrap()) };
    let z = unsafe { call_double(env, player, c.ent_z.unwrap()) };
    let args = [
        jvalue {
            l: level.as_raw(),
        },
        JValue::Double(x).as_jni(),
        JValue::Double(y).as_jni(),
        JValue::Double(z).as_jni(),
    ];
    let stand = unsafe { env.new_object_unchecked(as_class(cls), ctor, &args) };
    clr(env);
    let Ok(stand) = stand else {
        let _ = env.delete_local_ref(level);
        log_info("freecam: stand ctor failed");
        return false;
    };
    unsafe {
        if let Some(m) = c.set_invisible {
            call_void(env, &stand, m, &[JValue::Bool(1).as_jni()]);
        }
        if let Some(f) = c.no_physics {
            set_bool_field(env, &stand, f, true);
        }
        if let Some(m) = c.set_old_pos_rot {
            call_void(env, &stand, m, &[]);
        }
        call_bool(env, &level, add, &[jvalue { l: stand.as_raw() }]);
        if let Some(m) = c.set_camera_entity {
            call_void(env, mc, m, &[jvalue { l: stand.as_raw() }]);
        }
    }
    st.fc_entity = env.new_global_ref(&stand).ok();
    st.fc_base = (x, y, z);
    st.fc_off = (0.0, 0.0, 0.0);
    st.fc_last = Instant::now();
    let _ = env.delete_local_ref(stand);
    let _ = env.delete_local_ref(level);
    log_info("freecam: camera entity attached");
    st.fc_entity.is_some()
}

fn freecam_despawn(env: &mut JNIEnv, mc: &JObject, player: &JObject, c: &Cache, st: &mut MoveState) {
    unsafe {
        if let Some(m) = c.set_camera_entity {
            call_void(env, mc, m, &[jvalue { l: player.as_raw() }]);
        }
        if let Some(stand) = st.fc_entity.as_ref() {
            if let Some(m) = c.discard {
                call_void(env, stand.as_obj(), m, &[]);
            }
        }
    }
    st.fc_entity = None;
    let (vx, vy, vz) = st.fc_saved_vel;
    set_body_velocity(env, player, c, vx, vy, vz);
    log_info("freecam off (returned)");
}

fn freecam_tick(
    env: &mut JNIEnv,
    mc: &JObject,
    player: &JObject,
    c: &Cache,
    shared: *mut SinkyShared,
    st: &mut MoveState,
) {
    if shared.is_null() {
        return;
    }
    let want = unsafe { packed_read(ptr::addr_of!((*shared).enable_freecam)) } != 0;
    let enable = want && c.freecam_ok;
    if !enable {
        if st.fc_was {
            freecam_despawn(env, mc, player, c, st);
            st.fc_was = false;
        }
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).freecam_active), 0);
            packed_write(ptr::addr_of_mut!((*shared).freecam_dist), 0.0);
        }
        return;
    }

    if !st.fc_was {
        st.fc_saved_vel = read_body_velocity(env, player, c);
        if !freecam_spawn(env, mc, player, c, st) {
            return;
        }
        st.fc_was = true;
    }

    // Re-attach if the stand got dropped (respawn, chunk reload, dimension change).
    let removed = st
        .fc_entity
        .as_ref()
        .and_then(|s| {
            c.is_removed
                .map(|m| unsafe { call_bool(env, s.as_obj(), m, &[]) })
        })
        .unwrap_or(true);
    if removed {
        if let Some(old) = st.fc_entity.take() {
            if let Some(m) = c.discard {
                unsafe { call_void(env, old.as_obj(), m, &[]) };
            }
        }
        if !freecam_spawn(env, mc, player, c, st) {
            return;
        }
    }

    // Park the body: no drift, no fall.
    set_body_velocity(env, player, c, 0.0, 0.0, 0.0);
    unsafe {
        if let Some(g) = c.on_ground {
            set_bool_field(env, player, g, true);
        }
        if let Some(f) = c.fall_distance {
            set_float_field(env, player, f, 0.0);
        }
    }

    let now = Instant::now();
    let dt = (now.duration_since(st.fc_last).as_secs_f64()).clamp(0.0, 0.1);
    st.fc_last = now;

    let hspeed = clampf(
        unsafe { packed_read(ptr::addr_of!((*shared).freecam_hspeed)) },
        0.5,
        40.0,
    ) as f64;
    let vspeed = clampf(
        unsafe { packed_read(ptr::addr_of!((*shared).freecam_vspeed)) },
        0.1,
        20.0,
    ) as f64;

    let yaw = match c.get_y_rot {
        Some(m) => (unsafe { call_float(env, player, m) }) as f64,
        None => 0.0,
    };
    let (sy, cy) = (yaw.to_radians().sin(), yaw.to_radians().cos());
    let fwd = (-sy, 0.0, cy);
    let right = (-cy, 0.0, -sy);
    let fb = (key_down(VK_W.0) as i8 - key_down(VK_S.0) as i8) as f64;
    let lr = (key_down(VK_D.0) as i8 - key_down(VK_A.0) as i8) as f64;
    let ud = (key_down(VK_SPACE.0) as i8 - key_down(VK_SHIFT.0) as i8) as f64;

    st.fc_off.0 += (fwd.0 * fb + right.0 * lr) * hspeed * dt;
    st.fc_off.1 += ud * vspeed * dt;
    st.fc_off.2 += (fwd.2 * fb + right.2 * lr) * hspeed * dt;

    let (px, py, pz) = (
        st.fc_base.0 + st.fc_off.0,
        st.fc_base.1 + st.fc_off.1,
        st.fc_base.2 + st.fc_off.2,
    );

    if let Some(stand) = st.fc_entity.as_ref() {
        let stand = stand.as_obj();
        unsafe {
            if let Some(m) = c.set_pos {
                call_void(
                    env,
                    stand,
                    m,
                    &[
                        JValue::Double(px).as_jni(),
                        JValue::Double(py).as_jni(),
                        JValue::Double(pz).as_jni(),
                    ],
                );
            }
            if let Some(m) = c.get_x_rot {
                let pitch = call_float(env, player, m);
                if let Some(s) = c.set_x_rot {
                    call_void(env, stand, s, &[JValue::Float(pitch).as_jni()]);
                }
            }
            if let Some(m) = c.get_y_rot {
                let y = call_float(env, player, m);
                if let Some(s) = c.set_y_rot {
                    call_void(env, stand, s, &[JValue::Float(y).as_jni()]);
                }
            }
            if let Some(m) = c.set_old_pos_rot {
                call_void(env, stand, m, &[]);
            }
            if let Some(m) = c.set_camera_entity {
                call_void(env, mc, m, &[jvalue { l: stand.as_raw() }]);
            }
        }
    }

    let dist = (st.fc_off.0 * st.fc_off.0 + st.fc_off.1 * st.fc_off.1 + st.fc_off.2 * st.fc_off.2)
        .sqrt() as f32;
    unsafe {
        packed_write(ptr::addr_of_mut!((*shared).freecam_active), 1);
        packed_write(ptr::addr_of_mut!((*shared).freecam_dist), dist);
    }
}

fn airjump_tick(env: &mut JNIEnv, player: &JObject, c: &Cache, shared: *mut SinkyShared) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_airjump)) };
    if enable == 0 || !c.air_ok {
        return;
    }
    let _ = env.set_field_unchecked(player, c.on_ground.unwrap(), JValue::Bool(JNI_TRUE as u8));
    clr(env);
    if (unsafe { GetAsyncKeyState(VK_SPACE.0 as i32) }) as u16 & 0x8000 != 0 {
        if let Some(vel) = unsafe { call_object(env, player, c.get_delta.unwrap(), &[]) } {
            let x = unsafe { get_double_field(env, &vel, c.vx.unwrap()) };
            let z = unsafe { get_double_field(env, &vel, c.vz.unwrap()) };
            let args = [
                JValue::Double(x).as_jni(),
                JValue::Double(0.55).as_jni(),
                JValue::Double(z).as_jni(),
            ];
            unsafe { call_void(env, player, c.set_delta.unwrap(), &args) };
            let _ = env.delete_local_ref(vel);
        }
    }
}

fn is_storage_be(env: &mut JNIEnv, be: &JObject, c: &Cache) -> bool {
    for cls in [c.be_chest.as_ref(), c.be_ender.as_ref(), c.be_barrel.as_ref()]
        .into_iter()
        .flatten()
    {
        if env.is_instance_of(be, cls).unwrap_or(false) {
            return true;
        }
        clr(env);
    }
    false
}

fn push_chest_screen(
    shared: *mut SinkyShared,
    cam: &EspCam,
    x: i32,
    y: i32,
    z: i32,
    found: &mut i32,
    onscreen: &mut i32,
) {
    *found += 1;
    if *onscreen >= 256 {
        return;
    }
    let screen = if cam.use_matrix {
        w2s::world_to_screen_matrix(
            &cam.view,
            &cam.proj,
            x as f64 + 0.5 - cam.cx,
            y as f64 + 0.5 - cam.cy,
            z as f64 + 0.5 - cam.cz,
            cam.width,
            cam.height,
        )
    } else {
        w2s::world_to_screen(
            x as f64 + 0.5,
            y as f64 + 0.5,
            z as f64 + 0.5,
            cam.cx,
            cam.cy,
            cam.cz,
            cam.yaw,
            cam.pitch,
            cam.fov,
            cam.width,
            cam.height,
        )
    };
    if let Some((sx, sy)) = screen {
        let chest = SinkyChest {
            sx,
            sy,
            ok: 1,
            pad: [0; 3],
        };
        unsafe {
            packed_write(
                ptr::addr_of_mut!((*shared).chests[*onscreen as usize]),
                chest,
            );
        }
        *onscreen += 1;
    }
}

fn chest_esp_tick(
    env: &mut JNIEnv,
    mc: &JObject,
    player: &JObject,
    c: &Cache,
    shared: *mut SinkyShared,
) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_chest_esp)) };
    if enable == 0 || !c.esp_ok {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).chest_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).chest_onscreen), 0);
        }
        return;
    }

    let cam = acquire_esp_cam(env, mc, c, shared);
    if !cam.ok {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).chest_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).chest_onscreen), 0);
        }
        return;
    }

    let level = unsafe { get_object_field(env, mc, c.level.unwrap()) };
    let Some(level) = level else {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).chest_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).chest_onscreen), 0);
        }
        return;
    };

    let bx = unsafe { call_double(env, player, c.ent_x.unwrap()) }.floor() as i32;
    let by = unsafe { call_double(env, player, c.ent_y.unwrap()) }.floor() as i32;
    let bz = unsafe { call_double(env, player, c.ent_z.unwrap()) }.floor() as i32;

    let mut found = 0i32;
    let mut onscreen = 0i32;

    if c.chest_be_ok {
        const CR: i32 = 4;
        const MAX_DIST_SQ: i32 = 64 * 64;
        let pcx = bx >> 4;
        let pcz = bz >> 4;
        for cx in (pcx - CR)..=(pcx + CR) {
            for cz in (pcz - CR)..=(pcz + CR) {
                let loaded = unsafe {
                    call_bool(
                        env,
                        &level,
                        c.has_chunk.unwrap(),
                        &[JValue::Int(cx).as_jni(), JValue::Int(cz).as_jni()],
                    )
                };
                if !loaded {
                    continue;
                }
                let chunk = unsafe {
                    call_object(
                        env,
                        &level,
                        c.get_chunk.unwrap(),
                        &[JValue::Int(cx).as_jni(), JValue::Int(cz).as_jni()],
                    )
                };
                let Some(chunk) = chunk else { continue };
                let map = unsafe { call_object(env, &chunk, c.get_block_entities.unwrap(), &[]) };
                let values = map
                    .as_ref()
                    .and_then(|m| unsafe { call_object(env, m, c.map_values.unwrap(), &[]) });
                let iter = values
                    .as_ref()
                    .and_then(|v| unsafe { call_object(env, v, c.coll_iterator.unwrap(), &[]) });
                if let Some(iter) = iter.as_ref() {
                    loop {
                        let has = unsafe { call_bool(env, iter, c.iter_has_next.unwrap(), &[]) };
                        if !has {
                            break;
                        }
                        let be = unsafe { call_object(env, iter, c.iter_next.unwrap(), &[]) };
                        let Some(be) = be else { continue };
                        if is_storage_be(env, &be, c) {
                            if let Some(pos) =
                                unsafe { call_object(env, &be, c.be_get_pos.unwrap(), &[]) }
                            {
                                let x = unsafe { call_int(env, &pos, c.pos_get_x.unwrap()) };
                                let y = unsafe { call_int(env, &pos, c.pos_get_y.unwrap()) };
                                let z = unsafe { call_int(env, &pos, c.pos_get_z.unwrap()) };
                                let _ = env.delete_local_ref(pos);
                                let dx = x - bx;
                                let dy = y - by;
                                let dz = z - bz;
                                if dx * dx + dy * dy + dz * dz <= MAX_DIST_SQ {
                                    push_chest_screen(
                                        shared,
                                        &cam,
                                        x,
                                        y,
                                        z,
                                        &mut found,
                                        &mut onscreen,
                                    );
                                }
                            }
                        }
                        let _ = env.delete_local_ref(be);
                    }
                }
                if let Some(o) = iter {
                    let _ = env.delete_local_ref(o);
                }
                if let Some(o) = values {
                    let _ = env.delete_local_ref(o);
                }
                if let Some(o) = map {
                    let _ = env.delete_local_ref(o);
                }
                let _ = env.delete_local_ref(chunk);
            }
        }
    } else {
        const KR: i32 = 6;
        let block_pos_cls = as_class(c.block_pos.as_ref().unwrap());
        for x in (bx - KR)..=(bx + KR) {
            for z in (bz - KR)..=(bz + KR) {
                for y in (by - 3)..=(by + 3) {
                    let args = [
                        JValue::Int(x).as_jni(),
                        JValue::Int(y).as_jni(),
                        JValue::Int(z).as_jni(),
                    ];
                    let pos =
                        unsafe { env.new_object_unchecked(block_pos_cls, c.pos_ctor.unwrap(), &args) };
                    clr(env);
                    let Ok(pos) = pos else { continue };
                    let state = unsafe {
                        call_object(
                            env,
                            &level,
                            c.get_block_state.unwrap(),
                            &[jvalue { l: pos.as_raw() }],
                        )
                    };
                    if let Some(state_r) = state.as_ref() {
                        if is_storage(env, state_r, c) {
                            push_chest_screen(shared, &cam, x, y, z, &mut found, &mut onscreen);
                        }
                    }
                    if let Some(s) = state {
                        let _ = env.delete_local_ref(s);
                    }
                    let _ = env.delete_local_ref(pos);
                }
            }
        }
    }

    unsafe {
        packed_write(ptr::addr_of_mut!((*shared).chest_count), found);
        packed_write(ptr::addr_of_mut!((*shared).chest_onscreen), onscreen);
    }
    let _ = env.delete_local_ref(level);
}

fn player_esp_tick(
    env: &mut JNIEnv,
    mc: &JObject,
    local: &JObject,
    c: &Cache,
    shared: *mut SinkyShared,
) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_player_esp)) };
    if enable == 0 || !c.player_esp_ok {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).player_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).player_onscreen), 0);
        }
        return;
    }

    let cam = acquire_esp_cam(env, mc, c, shared);
    if !cam.ok {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).player_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).player_onscreen), 0);
        }
        return;
    }

    let level = unsafe { get_object_field(env, mc, c.level.unwrap()) };
    let Some(level) = level else {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).player_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).player_onscreen), 0);
        }
        return;
    };
    let cl = c.client_level.as_ref().unwrap();
    if !env.is_instance_of(&level, cl).unwrap_or(false) {
        clr(env);
        let _ = env.delete_local_ref(level);
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).player_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).player_onscreen), 0);
        }
        return;
    }

    let list = unsafe { call_object(env, &level, c.players.unwrap(), &[]) };
    let Some(list) = list else {
        let _ = env.delete_local_ref(level);
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).player_count), 0);
            packed_write(ptr::addr_of_mut!((*shared).player_onscreen), 0);
        }
        return;
    };

    let n = unsafe { call_int(env, &list, c.list_size.unwrap()) };
    let mut found = 0i32;
    let mut onscreen = 0i32;

    for i in 0..n {
        let p = unsafe { call_object(env, &list, c.list_get.unwrap(), &[JValue::Int(i).as_jni()]) };
        let Some(p) = p else { continue };
        if env.is_same_object(&p, local).unwrap_or(false) {
            let _ = env.delete_local_ref(p);
            continue;
        }
        found += 1;

        let x = unsafe { call_double(env, &p, c.ent_x.unwrap()) };
        let y = unsafe { call_double(env, &p, c.ent_y.unwrap()) };
        let z = unsafe { call_double(env, &p, c.ent_z.unwrap()) };

        let pose = unsafe { call_object(env, &p, c.get_pose.unwrap(), &[]) };
        let dims = pose.as_ref().and_then(|pose| unsafe {
            call_object(env, &p, c.get_dims.unwrap(), &[jvalue { l: pose.as_raw() }])
        });
        let box_ = dims.as_ref().and_then(|dims| unsafe {
            call_object(
                env,
                dims,
                c.dims_make_bb.unwrap(),
                &[
                    JValue::Double(x).as_jni(),
                    JValue::Double(y).as_jni(),
                    JValue::Double(z).as_jni(),
                ],
            )
        });

        if let Some(box_r) = box_.as_ref() {
            if onscreen < 64 {
                if let Some((x1, y1, x2, y2)) = aabb_to_screen(env, box_r, &cam, c) {
                    let mut hp = unsafe { call_float(env, &p, c.get_health.unwrap()) };
                    let mut max_hp = unsafe { call_float(env, &p, c.get_max_health.unwrap()) };
                    if max_hp < 1.0 {
                        max_hp = 20.0;
                    }
                    if hp < 0.0 {
                        hp = 0.0;
                    }
                    let player = SinkyPlayer {
                        x1,
                        y1,
                        x2,
                        y2,
                        hp,
                        max_hp,
                        ok: 1,
                        pad: [0; 3],
                    };
                    unsafe {
                        packed_write(ptr::addr_of_mut!((*shared).players[onscreen as usize]), player);
                    }
                    onscreen += 1;
                }
            }
        }

        if let Some(o) = box_ {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = dims {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = pose {
            let _ = env.delete_local_ref(o);
        }
        let _ = env.delete_local_ref(p);
    }

    unsafe {
        packed_write(ptr::addr_of_mut!((*shared).player_count), found);
        packed_write(ptr::addr_of_mut!((*shared).player_onscreen), onscreen);
    }
    let _ = env.delete_local_ref(list);
    let _ = env.delete_local_ref(level);
}

fn hitbox_tick(env: &mut JNIEnv, mc: &JObject, local: &JObject, c: &Cache, shared: *mut SinkyShared) {
    if shared.is_null() {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_hitbox)) };
    if enable == 0 || !c.hit_ok {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).hitbox_players), 0);
        }
        return;
    }

    let mut expand = unsafe { packed_read(ptr::addr_of!((*shared).hitbox_expand)) };
    if expand < 0.0 {
        expand = 0.0;
    }
    if expand > 3.0 {
        expand = 3.0;
    }
    if expand < 0.01 {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).hitbox_players), 0);
        }
        return;
    }

    let level = unsafe { get_object_field(env, mc, c.level.unwrap()) };
    let Some(level) = level else {
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).hitbox_players), 0);
        }
        return;
    };
    let cl = c.client_level.as_ref().unwrap();
    if !env.is_instance_of(&level, cl).unwrap_or(false) {
        let _ = env.delete_local_ref(level);
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).hitbox_players), 0);
        }
        return;
    }

    let list = unsafe { call_object(env, &level, c.players.unwrap(), &[]) };
    let Some(list) = list else {
        let _ = env.delete_local_ref(level);
        unsafe {
            packed_write(ptr::addr_of_mut!((*shared).hitbox_players), 0);
        }
        return;
    };

    let n = unsafe { call_int(env, &list, c.list_size.unwrap()) };
    let mut touched = 0i32;
    for i in 0..n {
        let p = unsafe { call_object(env, &list, c.list_get.unwrap(), &[JValue::Int(i).as_jni()]) };
        let Some(p) = p else { continue };
        if env.is_same_object(&p, local).unwrap_or(false) {
            let _ = env.delete_local_ref(p);
            continue;
        }

        let x = unsafe { call_double(env, &p, c.ent_x.unwrap()) };
        let y = unsafe { call_double(env, &p, c.ent_y.unwrap()) };
        let z = unsafe { call_double(env, &p, c.ent_z.unwrap()) };

        let pose = unsafe { call_object(env, &p, c.get_pose.unwrap(), &[]) };
        let dims = pose.as_ref().and_then(|pose| unsafe {
            call_object(env, &p, c.get_dims.unwrap(), &[jvalue { l: pose.as_raw() }])
        });
        let box_ = dims.as_ref().and_then(|dims| unsafe {
            call_object(
                env,
                dims,
                c.dims_make_bb.unwrap(),
                &[
                    JValue::Double(x).as_jni(),
                    JValue::Double(y).as_jni(),
                    JValue::Double(z).as_jni(),
                ],
            )
        });
        let big = box_.as_ref().and_then(|box_| unsafe {
            call_object(
                env,
                box_,
                c.aabb_inflate.unwrap(),
                &[JValue::Double(expand as f64).as_jni()],
            )
        });
        if let Some(big) = big.as_ref() {
            unsafe {
                call_void(env, &p, c.set_bb.unwrap(), &[jvalue { l: big.as_raw() }]);
            }
            touched += 1;
        }
        if let Some(o) = big {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = box_ {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = dims {
            let _ = env.delete_local_ref(o);
        }
        if let Some(o) = pose {
            let _ = env.delete_local_ref(o);
        }
        let _ = env.delete_local_ref(p);
    }

    unsafe {
        packed_write(ptr::addr_of_mut!((*shared).hitbox_players), touched);
    }
    let _ = env.delete_local_ref(list);
    let _ = env.delete_local_ref(level);
}

// --------------------------------------------------------------- fastbreak ---

/// FastBreak: while LMB is held on a block, zero the vanilla destroy delay and
/// re-issue continueDestroyBlock several times per pass. More destroy packets
/// and more progress per tick, so blocks pop almost instantly.
fn fastbreak_tick(env: &mut JNIEnv, mc: &JObject, c: &Cache, shared: *mut SinkyShared) {
    if shared.is_null() || !c.fastbreak_ok {
        return;
    }
    let enable = unsafe { packed_read(ptr::addr_of!((*shared).enable_fastbreak)) } != 0;
    if !enable || !key_down(VK_LBUTTON.0) {
        return;
    }
    let (Some(gm_f), Some(delay_f), Some(hit_f), Some(get_pos), Some(get_dir), Some(cont)) = (
        c.game_mode,
        c.destroy_delay,
        c.hit_result,
        c.get_block_pos,
        c.get_direction,
        c.continue_destroy,
    ) else {
        return;
    };
    let Some(bh) = c.block_hit.as_ref() else { return };
    let Some(gm) = (unsafe { get_object_field(env, mc, gm_f) }) else {
        return;
    };
    let Some(hit) = (unsafe { get_object_field(env, mc, hit_f) }) else {
        let _ = env.delete_local_ref(gm);
        return;
    };
    if !env.is_instance_of(&hit, bh).unwrap_or(false) {
        clr(env);
        let _ = env.delete_local_ref(hit);
        let _ = env.delete_local_ref(gm);
        return;
    }
    let pos = unsafe { call_object(env, &hit, get_pos, &[]) };
    let dir = unsafe { call_object(env, &hit, get_dir, &[]) };
    if let (Some(pos), Some(dir)) = (pos.as_ref(), dir.as_ref()) {
        let n = clampf(
            unsafe { packed_read(ptr::addr_of!((*shared).fastbreak_mult)) },
            1.0,
            16.0,
        ) as i32;
        for _ in 0..n {
            unsafe {
                set_int_field(env, &gm, delay_f, 0);
                call_bool(
                    env,
                    &gm,
                    cont,
                    &[jvalue { l: pos.as_raw() }, jvalue { l: dir.as_raw() }],
                );
            }
        }
    }
    if let Some(o) = pos {
        let _ = env.delete_local_ref(o);
    }
    if let Some(o) = dir {
        let _ = env.delete_local_ref(o);
    }
    let _ = env.delete_local_ref(hit);
    let _ = env.delete_local_ref(gm);
}

fn get_minecraft(env: &mut JNIEnv, c: &Cache) -> Option<JObject<'static>> {
    if let (Some(mc), Some(instance)) = (c.mc.as_ref(), c.instance) {
        let r = env.get_static_field_unchecked(
            as_class(mc),
            instance,
            JavaType::Object("net/minecraft/client/Minecraft".into()),
        );
        clr(env);
        if let Ok(JValueGen::Object(o)) = r {
            if !o.is_null() {
                return Some(unsafe { std::mem::transmute(o) });
            }
        }
    }
    if let (Some(mc), Some(get_instance)) = (c.mc.as_ref(), c.get_instance) {
        let r = unsafe {
            env.call_static_method_unchecked(as_class(mc), get_instance, ReturnType::Object, &[])
        };
        clr(env);
        if let Ok(JValueGen::Object(o)) = r {
            if !o.is_null() {
                return Some(unsafe { std::mem::transmute(o) });
            }
        }
    }
    None
}

fn read_version(env: &mut JNIEnv, c: &Cache, shared: *mut SinkyShared) {
    if shared.is_null() {
        return;
    }
    let (Some(sc), Some(cv), Some(name_m)) =
        (c.shared_constants.as_ref(), c.cur_version, c.version_name)
    else {
        return;
    };
    let Some(ver) = (unsafe { call_static_object(env, as_class(sc), cv, &[]) }) else {
        return;
    };
    let Some(s) = (unsafe { call_object(env, &ver, name_m, &[]) }) else {
        let _ = env.delete_local_ref(ver);
        return;
    };
    let js = unsafe { JString::from_raw(s.into_raw()) };
    let text = env.get_string(&js).ok().map(String::from);
    if let Some(text) = text {
        unsafe {
            (*shared).set_version(&text);
        }
        log_info(&format!("mc version: {text}"));
        if !text.starts_with("26.1") {
            log_info(&format!(
                "version {text} != 26.1.x — movement features may be unavailable"
            ));
        }
    }
    let _ = env.delete_local_ref(ver);
}

fn tick(
    env: &mut JNIEnv,
    c: &Cache,
    shared: *mut SinkyShared,
    st: &mut MoveState,
    last_chest: &mut Instant,
    last_player: &mut Instant,
    last_hitbox: &mut Instant,
    last_fastbreak: &mut Instant,
) {
    let Some(mc) = get_minecraft(env, c) else {
        return;
    };
    let player = unsafe { get_object_field(env, &mc, c.player.unwrap()) };
    if let Some(player) = player {
        let freecam_on = unsafe { packed_read(ptr::addr_of!((*shared).enable_freecam)) } != 0;
        let flight_on = unsafe { packed_read(ptr::addr_of!((*shared).enable_flight)) } != 0;

        // FreeCam owns the body position; Flight owns the vertical axis.
        freecam_tick(env, &mc, &player, c, shared, st);
        flight_tick(env, &player, c, shared, st);
        if !flight_on && !freecam_on {
            airjump_tick(env, &player, c, shared);
            nofall_tick(env, &player, c, shared);
        }
        timer_tick(env, &mc, c, shared, st);

        let now = Instant::now();
        if now.duration_since(*last_fastbreak) >= Duration::from_millis(16) {
            fastbreak_tick(env, &mc, c, shared);
            *last_fastbreak = now;
        }
        let chest_iv = if c.chest_be_ok {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(400)
        };
        if now.duration_since(*last_chest) >= chest_iv {
            chest_esp_tick(env, &mc, &player, c, shared);
            *last_chest = now;
        }
        if now.duration_since(*last_player) >= Duration::from_millis(33) {
            player_esp_tick(env, &mc, &player, c, shared);
            *last_player = now;
        }
        if now.duration_since(*last_hitbox) >= Duration::from_millis(16) {
            hitbox_tick(env, &mc, &player, c, shared);
            *last_hitbox = now;
        }
        let _ = env.delete_local_ref(player);
    } else {
        clr(env);
        if !shared.is_null() {
            unsafe {
                packed_write(ptr::addr_of_mut!((*shared).chest_count), 0);
                packed_write(ptr::addr_of_mut!((*shared).chest_onscreen), 0);
                packed_write(ptr::addr_of_mut!((*shared).player_count), 0);
                packed_write(ptr::addr_of_mut!((*shared).player_onscreen), 0);
                packed_write(ptr::addr_of_mut!((*shared).hitbox_players), 0);
            }
        }
    }
    let _ = env.delete_local_ref(mc);
}

fn wait_vm() -> Option<*mut jni::sys::JavaVM> {
    for _ in 0..1200 {
        let jvm = unsafe { GetModuleHandleW(windows::core::w!("jvm.dll")) }.ok();
        if let Some(jvm) = jvm {
            if !jvm.is_invalid() {
                let proc = unsafe { GetProcAddress(jvm, PCSTR(b"JNI_GetCreatedJavaVMs\0".as_ptr())) };
                if let Some(proc) = proc {
                    let fn_ptr: JniGetCreatedJavaVms = unsafe { std::mem::transmute(proc) };
                    let mut vm: *mut jni::sys::JavaVM = ptr::null_mut();
                    let mut n: jint = 0;
                    let rc = unsafe { fn_ptr(&mut vm, 1, &mut n) };
                    if rc == JNI_OK && n > 0 && !vm.is_null() {
                        return Some(vm);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

unsafe fn get_jvmti(vm: &JavaVM) -> Option<*mut JvmtiEnv> {
    let raw = vm.get_java_vm_pointer();
    let invoke = &**(raw as *mut *const jni::sys::JNIInvokeInterface_);
    let get_env = invoke.GetEnv?;
    let mut jvmti: *mut c_void = ptr::null_mut();
    let rc = get_env(raw, &mut jvmti, JVMTI_VERSION_1_2);
    if rc != JNI_OK || jvmti.is_null() {
        return None;
    }
    Some(jvmti as *mut JvmtiEnv)
}

pub fn worker() {
    let Some(map) = SharedMap::open() else {
        log_info("shared mem failed");
        return;
    };
    let shared = map.ptr;
    SHARED_PTR.store(shared as usize, Ordering::SeqCst);
    log_info("hybrid internal started");

    let Some(vm_ptr) = wait_vm() else {
        set_status(shared, "no JavaVM");
        map.close();
        return;
    };

    let vm = match unsafe { JavaVM::from_raw(vm_ptr) } {
        Ok(v) => v,
        Err(_) => {
            set_status(shared, "attach fail");
            map.close();
            return;
        }
    };

    let mut env_guard = match vm.attach_current_thread() {
        Ok(e) => e,
        Err(_) => {
            set_status(shared, "attach fail");
            map.close();
            return;
        }
    };
    let env: &mut JNIEnv = &mut env_guard;

    let Some(jvmti) = (unsafe { get_jvmti(&vm) }) else {
        set_status(shared, "jvmti fail");
        drop(env_guard);
        unsafe {
            let _ = vm.detach_current_thread();
        }
        map.close();
        return;
    };

    let mut cache = Cache::default();
    for _ in 0..600 {
        if !RUN.load(Ordering::SeqCst) {
            break;
        }
        if build_cache(env, jvmti, &mut cache) {
            unsafe {
                packed_write(ptr::addr_of_mut!((*shared).jni_ok), 1);
            }
            read_version(env, &cache, shared);
            if cache.esp_ok {
                set_status(
                    shared,
                    if cache.player_esp_ok {
                        "jni ok + player esp"
                    } else {
                        "jni ok air+chest"
                    },
                );
            } else {
                set_status(
                    shared,
                    if cache.hit_ok {
                        "jni ok air+hit"
                    } else {
                        "jni ok air only"
                    },
                );
            }
            let status = unsafe {
                let bytes: Vec<u8> = (*shared)
                    .status
                    .iter()
                    .map(|&c| c as u8)
                    .take_while(|&b| b != 0)
                    .collect();
                String::from_utf8_lossy(&bytes).into_owned()
            };
            log_info(&status);
            break;
        }
        drop_cache(env, &mut cache);
        set_status(shared, "resolving...");
        std::thread::sleep(Duration::from_millis(500));
    }

    let mut state = MoveState::default();
    let mut last_chest = Instant::now() - Duration::from_secs(1);
    let mut last_player = Instant::now() - Duration::from_secs(1);
    let mut last_hitbox = Instant::now() - Duration::from_secs(1);
    let mut last_fastbreak = Instant::now() - Duration::from_secs(1);

    while RUN.load(Ordering::SeqCst) {
        let unload = unsafe { packed_read(ptr::addr_of!((*shared).unload)) };
        if unload != 0 || (unsafe { GetAsyncKeyState(VK_DELETE.0 as i32) } as u16 & 1) != 0 {
            set_status(shared, "unloading");
            break;
        }
        if cache.air_ok {
            tick(
                env,
                &cache,
                shared,
                &mut state,
                &mut last_chest,
                &mut last_player,
                &mut last_hitbox,
                &mut last_fastbreak,
            );
        }
        std::thread::sleep(Duration::from_millis(8));
    }

    // --- restore vanilla state before detaching ---
    if let Some(mc) = get_minecraft(env, &cache) {
        if let Some(player) = unsafe { get_object_field(env, &mc, cache.player.unwrap()) } {
            if state.fc_was {
                freecam_despawn(env, &mc, &player, &cache, &mut state);
                state.fc_was = false;
            }
            if state.flight_was {
                restore_abilities(env, &player, &cache, &mut state);
                state.flight_was = false;
            }
            let _ = env.delete_local_ref(player);
        }
        if state.timer_was {
            apply_ms_per_tick(env, &mc, &cache, 50.0);
            state.timer_was = false;
        }
        let _ = env.delete_local_ref(mc);
    }
    if let Some(stand) = state.fc_entity.take() {
        if let Some(m) = cache.discard {
            unsafe { call_void(env, stand.as_obj(), m, &[]) };
        }
    }

    drop_cache(env, &mut cache);
    drop(env_guard);
    unsafe {
        let _ = vm.detach_current_thread();
    }
    RUN.store(false, Ordering::SeqCst);
    SHARED_PTR.store(0, Ordering::SeqCst);
    map.close();
    log_info("internal stopped");

    let self_mod = SELF_MODULE.load(Ordering::SeqCst);
    if self_mod != 0 {
        unsafe {
            FreeLibraryAndExitThread(HMODULE(self_mod as _), 0);
        }
    }
}

pub fn start(self_module: HMODULE) {
    SELF_MODULE.store(self_module.0 as usize, Ordering::SeqCst);
    if RUN.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| worker());
}

pub fn stop(_shared_hint: Option<*mut SinkyShared>) {
    RUN.store(false, Ordering::SeqCst);
    let p = SHARED_PTR.load(Ordering::SeqCst);
    if p != 0 {
        unsafe {
            packed_write(ptr::addr_of_mut!((*(p as *mut SinkyShared)).unload), 1);
        }
    }
}
