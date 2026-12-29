/* A program that plays a tone, for the tests: it says it is whoever it is told to.
 *
 *   tone NAME BINARY FREQ [late MS | becomes MS NAME FREQ | mic | records]
 *
 * late:    gives no name and no binary until MS ms have passed, playing all along
 * becomes: after MS ms plays FREQ instead, and only LEAD ms later says it is NAME: the news comes
 *          after the sound (LEAD: from the environment, 0 without it)
 * mic:     records too (whatever the session manager links it to)
 * records: records what the output plays
 */
#include <math.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <stdatomic.h>
#include <stdlib.h>

static struct pw_stream *playing;
static _Atomic double freq;
static double phase;

static void on_process(void *data) {
    struct pw_buffer *b = pw_stream_dequeue_buffer(playing);
    if (!b) return;
    struct spa_data *d = &b->buffer->datas[0];
    float *out = d->data;
    uint32_t frames = d->maxsize / 8;
    if (b->requested && b->requested < frames) frames = b->requested;
    for (uint32_t i = 0; i < frames; i++) {
        phase += 2 * M_PI * freq / 48000;
        out[2 * i] = out[2 * i + 1] = 0.2 * sin(phase);
    }
    d->chunk->offset = 0;
    d->chunk->stride = 8;
    d->chunk->size = frames * 8;
    pw_stream_queue_buffer(playing, b);
}

static const struct pw_stream_events play_events = {PW_VERSION_STREAM_EVENTS, .process = on_process};

static struct pw_core *core;
static const char *new_name, *new_binary;
static double new_freq;
static struct pw_main_loop *loop;
static struct spa_source *timer;

static void on_timer(void *data, uint64_t expirations) {
    if (freq != new_freq) {
        const char *ms = getenv("LEAD");
        struct timespec lead = {0, (ms ? atoi(ms) : 0) * 1000000L + 1};
        freq = new_freq;
        pw_loop_update_timer(pw_main_loop_get_loop(loop), timer, &lead, NULL, false);
        return;
    }
    struct spa_dict_item items[] = {
        SPA_DICT_ITEM_INIT(PW_KEY_APP_NAME, new_name),
        SPA_DICT_ITEM_INIT(PW_KEY_APP_PROCESS_BINARY, new_binary),
    };
    pw_core_update_properties(core, &SPA_DICT_INIT_ARRAY(items));
}

int main(int argc, char **argv) {
    pw_init(NULL, NULL);
    const char *name = argv[1], *binary = argv[2], *mode = argc > 4 ? argv[4] : "";
    int late = !strcmp(mode, "late"), becomes = !strcmp(mode, "becomes");
    freq = atof(argv[3]);
    loop = pw_main_loop_new(NULL);
    struct pw_context *context = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
    core = pw_context_connect(context,
        pw_properties_new(PW_KEY_APP_NAME, late ? "" : name, PW_KEY_APP_PROCESS_BINARY, late ? "" : binary, NULL), 0);
    if (!core) return 1;
    uint8_t space[1024];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(space, sizeof(space));
    const struct spa_pod *params[] = {spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat,
        &SPA_AUDIO_INFO_RAW_INIT(.format = SPA_AUDIO_FORMAT_F32, .rate = 48000, .channels = 2,
                                 .position = {SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR}))};
    struct spa_hook hook;
    playing = pw_stream_new(core, "tone", pw_properties_new(PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback", PW_KEY_MEDIA_NAME, "SECRET TITLE", PW_KEY_NODE_NAME, "tone", NULL));
    pw_stream_add_listener(playing, &hook, &play_events, NULL);
    pw_stream_connect(playing, PW_DIRECTION_OUTPUT, PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS, params, 1);
    int records = !strcmp(mode, "records");
    if (records || !strcmp(mode, "mic")) {
        struct pw_stream *mic = pw_stream_new(core, "mic", pw_properties_new(PW_KEY_MEDIA_TYPE, "Audio",
            PW_KEY_MEDIA_CATEGORY, "Capture", PW_KEY_NODE_NAME, "mic",
            PW_KEY_STREAM_CAPTURE_SINK, records ? "true" : "false", NULL));
        pw_stream_connect(mic, PW_DIRECTION_INPUT, PW_ID_ANY,
            PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, params, 1);
    }
    if (late || becomes) {
        int ms = atoi(argv[5]);
        new_name = late ? name : argv[6];
        new_binary = binary;
        new_freq = late ? freq : atof(argv[7]);
        struct timespec at = {ms / 1000, ms % 1000 * 1000000L};
        timer = pw_loop_add_timer(pw_main_loop_get_loop(loop), on_timer, NULL);
        pw_loop_update_timer(pw_main_loop_get_loop(loop), timer, &at, NULL, false);
    }
    pw_main_loop_run(loop);
    return 0;
}
