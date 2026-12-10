//! Verified GTA VI (build 1.0.2.1 / nativedb 1794606036) script command wrappers for
//! mission blips, script threads, and mission flags.

use viper::commands::Args;
use viper::{Game, Vec3};

pub mod hash {
    // HUD / MAP
    pub const DOES_BLIP_EXIST: u64 = 0xBF7F_4C4E_327D_05E8;
    pub const GET_BLIP_COORDS: u64 = 0x6842_59FC_DFE3_CE68;
    pub const IS_WAYPOINT_ACTIVE: u64 = 0x3954_A11B_DFD4_E440;
    pub const SET_WAYPOINT_OFF: u64 = 0xFDF2_CBC6_0573_BE17;
    pub const GET_WAYPOINT_COORDS: u64 = 0x3C08_78C4_D64C_F2F8;
    pub const IS_BLIP_ATTACHED_TO_ANY_ENTITY: u64 = 0x7072_A1E1_1609_8987;

    // SCRIPT / SYSTEM
    pub const DOES_SCRIPT_WITH_NAME_HASH_EXIST: u64 = 0x609D_7D7B_5CB1_768B;
    pub const SET_SCRIPT_WITH_NAME_HASH_AS_NO_LONGER_NEEDED: u64 = 0x9837_C9E1_AF8D_C5EA;
    pub const IS_THREAD_ACTIVE: u64 = 0x2705_9BE8_B916_51C9;
    pub const GET_HASH_OF_THREAD: u64 = 0xCA4D_7C2F_8DB3_4762;
    pub const REQUEST_THREAD_EXIT: u64 = 0xA852_9B93_821B_9BCE;
    pub const TERMINATE_THREAD: u64 = 0xBF15_E5AD_7812_AD51;
    pub const SHUTDOWN_LOADING_SCREEN: u64 = 0x7779_2520_03E8_6281;
    pub const START_NEW_SCRIPT_WITH_NAME_HASH: u64 = 0x5ACC_C56D_14E3_983C;

    // MISC / UILOG
    pub const SET_MISSION_FLAG: u64 = 0xA57D_0A7C_46C5_70F5;
    pub const UILOG_CLEAR_CACHED_OBJECTIVE: u64 = 0xD884_BE07_200F_2BE8;
}

pub fn does_blip_exist(g: &Game<'_>, blip_id: u32) -> bool {
    let mut a = Args::new();
    a.u32(blip_id);
    // SAFETY: `HUD::DOES_BLIP_EXIST(Blip) -> BOOL`.
    unsafe { g.call_by_hash(hash::DOES_BLIP_EXIST, &a, 1) }
        .is_some_and(|r| r.bool())
}

pub fn get_blip_coords(g: &Game<'_>, blip_id: u32) -> Option<Vec3> {
    let mut a = Args::new();
    a.u32(blip_id);
    // SAFETY: `HUD::GET_BLIP_COORDS(Blip) -> Vector3` (2 result slots).
    let v = unsafe { g.call_by_hash(hash::GET_BLIP_COORDS, &a, 2) }?.vec3();
    (v.x.is_finite() && v.y.is_finite() && v.z.is_finite()).then_some(v)
}

pub fn is_blip_attached_to_entity(g: &Game<'_>, blip_id: u32) -> bool {
    let mut a = Args::new();
    a.u32(blip_id);
    // SAFETY: `MAP::_IS_BLIP_ATTACHED_TO_ANY_ENTITY(Blip) -> BOOL`.
    unsafe { g.call_by_hash(hash::IS_BLIP_ATTACHED_TO_ANY_ENTITY, &a, 1) }
        .is_some_and(|r| r.bool())
}

pub fn is_waypoint_active(g: &Game<'_>) -> bool {
    // SAFETY: `HUD::IS_WAYPOINT_ACTIVE() -> BOOL`.
    unsafe { g.call_by_hash(hash::IS_WAYPOINT_ACTIVE, &Args::new(), 1) }
        .is_some_and(|r| r.bool())
}

pub fn get_waypoint_coords(g: &Game<'_>) -> Option<Vec3> {
    if !is_waypoint_active(g) {
        return None;
    }
    // SAFETY: `MAP::_GET_WAYPOINT_COORDS() -> Vector3` (2 result slots).
    let v = unsafe { g.call_by_hash(hash::GET_WAYPOINT_COORDS, &Args::new(), 2) }?.vec3();
    (v.x.is_finite() && v.y.is_finite() && v.z.is_finite() && (v.x != 0.0 || v.y != 0.0))
        .then_some(v)
}

pub fn set_waypoint_off(g: &Game<'_>) -> bool {
    // SAFETY: `HUD::SET_WAYPOINT_OFF() -> void`.
    unsafe { g.call_by_hash(hash::SET_WAYPOINT_OFF, &Args::new(), 0) }.is_some()
}

pub fn does_script_exist(g: &Game<'_>, script_hash: u32) -> bool {
    let mut a = Args::new();
    a.u32(script_hash);
    // SAFETY: `SCRIPT::DOES_SCRIPT_WITH_NAME_HASH_EXIST(Hash) -> BOOL`.
    unsafe { g.call_by_hash(hash::DOES_SCRIPT_WITH_NAME_HASH_EXIST, &a, 1) }
        .is_some_and(|r| r.bool())
}

pub fn start_new_script_with_name_hash(
    g: &Game<'_>,
    script_hash: u32,
    stack_size: i32,
) -> Option<u32> {
    let args_buf: [u64; 4] = [0; 4];
    let mut a = Args::new();
    a.u32(script_hash)
        .ptr(args_buf.as_ptr())
        .i32(stack_size)
        .u32(0);
    // SAFETY: `SYSTEM::START_NEW_SCRIPT_WITH_NAME_HASH(Hash, Any*, int, Any) -> Hash (threadId)`.
    let tid = unsafe { g.call_by_hash(hash::START_NEW_SCRIPT_WITH_NAME_HASH, &a, 1) }?.u32();
    (tid != 0).then_some(tid)
}

pub fn release_script_hash(g: &Game<'_>, script_hash: u32) {
    let mut a = Args::new();
    a.u32(script_hash);
    // SAFETY: `SCRIPT::SET_SCRIPT_WITH_NAME_HASH_AS_NO_LONGER_NEEDED(Hash) -> void`.
    let _ = unsafe { g.call_by_hash(hash::SET_SCRIPT_WITH_NAME_HASH_AS_NO_LONGER_NEEDED, &a, 0) };
}

pub fn is_thread_active(g: &Game<'_>, thread_id: u32) -> bool {
    let mut a = Args::new();
    a.i32(thread_id as i32).bool(false);
    // SAFETY: `SCRIPT::IS_THREAD_ACTIVE(int, BOOL) -> BOOL`.
    unsafe { g.call_by_hash(hash::IS_THREAD_ACTIVE, &a, 1) }
        .is_some_and(|r| r.bool())
}

pub fn get_hash_of_thread(g: &Game<'_>, thread_id: u32) -> Option<u32> {
    let mut a = Args::new();
    a.i32(thread_id as i32);
    // SAFETY: `SCRIPT::_GET_HASH_OF_THREAD(int) -> Hash`.
    let h = unsafe { g.call_by_hash(hash::GET_HASH_OF_THREAD, &a, 1) }?.u32();
    (h != 0).then_some(h)
}

pub fn request_thread_exit(g: &Game<'_>, thread_id: u32) -> bool {
    let mut a = Args::new();
    a.i32(thread_id as i32);
    // SAFETY: `SCRIPT::_REQUEST_THREAD_EXIT(int) -> void`.
    unsafe { g.call_by_hash(hash::REQUEST_THREAD_EXIT, &a, 0) }.is_some()
}

pub fn terminate_thread(g: &Game<'_>, thread_id: u32) -> bool {
    let mut a = Args::new();
    a.i32(thread_id as i32);
    // SAFETY: `SCRIPT::TERMINATE_THREAD(int) -> void`.
    unsafe { g.call_by_hash(hash::TERMINATE_THREAD, &a, 0) }.is_some()
}

pub fn shutdown_loading_screen(g: &Game<'_>) {
    // SAFETY: `SCRIPT::SHUTDOWN_LOADING_SCREEN() -> void`.
    let _ = unsafe { g.call_by_hash(hash::SHUTDOWN_LOADING_SCREEN, &Args::new(), 0) };
}

pub fn set_mission_flag(g: &Game<'_>, on: bool) -> bool {
    let mut a = Args::new();
    a.bool(on);
    // SAFETY: `MISC::SET_MISSION_FLAG(BOOL) -> void`.
    unsafe { g.call_by_hash(hash::SET_MISSION_FLAG, &a, 0) }.is_some()
}

pub fn clear_cached_objective(g: &Game<'_>) {
    // SAFETY: `UILOG::_UILOG_CLEAR_CACHED_OBJECTIVE() -> void`.
    let _ = unsafe { g.call_by_hash(hash::UILOG_CLEAR_CACHED_OBJECTIVE, &Args::new(), 0) };
}
