// Generated from Android Rust exports; do not edit.
#ifndef CS2_ANDROID_FFI_H
#define CS2_ANDROID_FFI_H
#include "cs2_host_abi.h"
#define CS2_ANDROID_EXPORTS_SIGNATURE UINT64_C(0x7b346b5d14dec754)
#define CS2_ANDROID_WIRE_SIGNATURE UINT64_C(0xa87d1ae289b50c22)
extern uint64_t cs2_android_abi_signature(void);
extern uint64_t cs2_android_wire_signature(void);
extern char const * cs2_android_diagnostic(uint64_t id);
extern uint64_t cs2_android_open(char const * game, char const * saves, int32_t story);
extern int64_t cs2_android_tick_delay_ns(uint64_t id, int32_t reset);
extern int32_t cs2_android_retry_delay(uint64_t id);
extern int32_t cs2_android_gpu_timing(uint64_t * sequence, uint64_t * elapsed_ns);
extern uint64_t cs2_android_open_profiled_v4(char const * game, char const * saves, int32_t story, int32_t language, HostFrameTiming * timing);
extern uint64_t cs2_android_open_profiled_v5(char const * game, char const * saves, int32_t story, int32_t language, HostFrameTiming * timing, uint64_t available_memory);
extern int32_t cs2_android_close(uint64_t id);
extern int32_t cs2_android_trim_memory(uint64_t id, int32_t severe);
extern int32_t cs2_android_message_lists(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_scene_tools(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_scene_tool_action(uint64_t id, uint32_t task, uint32_t operation, uint32_t parameter, uint32_t value);
extern int32_t cs2_android_tweet(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_tweet_cancel(uint64_t id);
extern int32_t cs2_android_tweet_count(uint8_t const * body, size_t body_length, uint8_t const * suffix, size_t suffix_length);
extern int32_t cs2_android_tweet_result(uint64_t id, uint64_t request, uint32_t outcome, uint32_t value, uint8_t const * bytes, size_t length);
extern int32_t cs2_android_system_open(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_system_open_result(uint64_t id, uint64_t request, uint8_t const * error, size_t length);
extern int32_t cs2_android_dialog(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_dialog_result(uint64_t id, uint64_t request, int32_t shown);
extern int32_t cs2_android_message_list_action(uint64_t id, uint32_t task, uint32_t operation, uint32_t value);
extern int32_t cs2_android_enqueue_input(uint64_t id, uint32_t kind, int32_t a, int32_t b, uint64_t input_mono_us, int64_t event_to_ui_ms, uint64_t input_id);
extern int32_t cs2_android_take_consumed_input(uint64_t id, uint64_t * input_id, uint64_t * input_mono_us, int64_t * event_to_ui_ms, uint64_t * ui_to_worker_us);
extern int32_t cs2_android_step_profiled_v4(uint64_t id, uint32_t budget, HostFrameTiming * timing, char const * * story_row, uint64_t frame, uint64_t step_call, char const * * detail_rows);
extern int32_t cs2_android_size(uint64_t id, uint32_t axis);
extern int32_t cs2_android_take_pointer(uint64_t id, int32_t * output);
extern char const * cs2_android_take_clipboard(uint64_t id);
extern int32_t cs2_android_take_cursor_visibility(uint64_t id);
extern int32_t cs2_android_cursor_image(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_text_entry(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_text_entry_result(uint64_t id, uint64_t request, int32_t accepted, uint8_t const * text, size_t length);
extern int32_t cs2_android_general_window_policy(uint64_t id);
extern int32_t cs2_android_general_window_caption(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_take_window_request(uint64_t id);
extern int32_t cs2_android_request_fullscreen(uint64_t id, int32_t fullscreen);
extern int32_t cs2_android_window_mode(uint64_t id, int32_t windowed);
extern int32_t cs2_android_window_ui(uint64_t id, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_image_import_result(uint64_t id, uint64_t request, int32_t action, int32_t fd, uint8_t const * name, size_t length);
extern int32_t cs2_android_window_ui_action(uint64_t id, uint64_t request, uint32_t action, uint32_t a, uint32_t _b, uint32_t _c);
extern int32_t cs2_android_settings_font_preview(uint64_t id, uint64_t request, uint32_t face, uint32_t bold, uint8_t const * * output, size_t * length);
extern int32_t cs2_android_settings_apply(uint64_t id, uint64_t request, uint8_t const * bytes, size_t length);
extern int32_t cs2_android_take_clipboard_wide(uint64_t id, uint16_t const * * output, size_t * length);
extern int32_t cs2_android_input(uint64_t id, uint32_t kind, int32_t a, int32_t b);
extern int32_t cs2_android_text(uint64_t id, uint32_t kind, uint8_t const * bytes, size_t length, int32_t start, int32_t end);
extern int32_t cs2_android_copy_frame(uint8_t * buffer, int32_t width, int32_t height, int32_t stride);
extern int32_t cs2_android_borrow_frame_rgba(uint8_t const * * pixels);
extern int32_t cs2_android_publish_frame(uint64_t id, uint64_t revision);
extern int32_t cs2_android_begin_presentation(uint64_t id, uint64_t * revision, int32_t * width, int32_t * height);
extern int32_t cs2_android_end_presentation(int32_t result);
extern int32_t cs2_android_vulkan_candidate(void * window);
extern int32_t cs2_android_present_vulkan(void * window);
extern void cs2_android_detach_vulkan(uint64_t id);
extern void cs2_android_vulkan_display_stats_enable(int32_t enabled);
extern int32_t cs2_android_vulkan_display_stats(uint64_t * output);
extern char const * cs2_android_last_error(void);
static inline uint64_t cs2_android_expected_abi(void) {
    uint64_t base = CS2_HOST_ABI_SIGNATURE ^ CS2_ANDROID_EXPORTS_SIGNATURE;
    return ((base << 17) | (base >> 47)) ^ CS2_ANDROID_WIRE_SIGNATURE;
}
#endif
