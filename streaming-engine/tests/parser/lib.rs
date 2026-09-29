// Host-only parser/remuxer tests. FFmpeg is stubbed, so these do not validate
// decoding; the production Emscripten build still links the actual decoder.
#[allow(dead_code)]
#[path = "../../src/main.rs"]
mod engine;

#[no_mangle]
extern "C" fn init_audio(
    _: *const std::os::raw::c_char, _: i32, _: i32, _: i32, _: *const u8, _: i32,
) -> i32 { 0 }

#[no_mangle]
extern "C" fn decode_audio(_: *const u8, _: i32, _: i64, _: u32, _: u32) -> i32 { 0 }

#[no_mangle]
extern "C" fn get_decoded_audio_dts() -> i64 { 0 }

#[no_mangle]
extern "C" fn free_audio() {}

#[no_mangle]
extern "C" fn reset_audio() {}

#[no_mangle]
extern "C" fn flush_audio() -> i32 { 0 }

#[no_mangle]
extern "C" fn audio_error_message(_: i32) -> *const std::os::raw::c_char {
    std::ptr::null()
}
