/* A credential-free, single-session Xbox Party media subprocess.
 * Bounded JSON lines over owned stdio. Only its parent authorizes audio. */
#define _POSIX_C_SOURCE 200809L
#define GST_USE_UNSTABLE_API
#include <gst/gst.h>
#include <gst/audio/audio.h>
#include <gst/rtp/rtp.h>
#include <gst/webrtc/webrtc.h>
#include <json-glib/json-glib.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <string.h>
#include <unistd.h>

#define RECV_SLOTS 15
#define AUDIO_CAPS "audio/x-raw,format=S16LE,rate=48000,channels=1"
#define LEVEL_STAGE "level post-messages=false audio-level-meta=true ! "
#define RTP_LEVEL_URI "urn:ietf:params:rtp-hdrext:ssrc-audio-level"
#define OPUS_CAPS "application/x-rtp,media=audio,encoding-name=OPUS,clock-rate=48000,payload=(int)111"
#define RTP_MID_URI "urn:ietf:params:rtp-hdrext:sdes:mid"
#define MAX_SDP (100 * 1024)
#define MAX_FRAME (384 * 1024)
#define MAX_CONTROL (32 * 1024)

#ifdef NEXUS_MEDIA_TEST
#define PLAYBACK "fakesink name=playback signal-handoffs=true sync=false async=false"
#ifdef NEXUS_TEST_CAPTURE
#define CAPTURE NEXUS_TEST_CAPTURE
#else
#define CAPTURE "audiotestsrc name=nexus-mic-source is-live=true wave=sine volume=0.2"
#endif
#else
#define PLAYBACK "pulsesink name=playback async=false"
#define CAPTURE "pulsesrc name=nexus-mic-source"
#endif

struct track {
    GstPad *source;
    GstPad *meter;
    gboolean granted;
    GstElement *bin, *gate, *output, *sink;
    gchar *mid;
    guint serial;
    gboolean live, installing;
#ifdef NEXUS_MEDIA_TEST
    gint decoded;
#endif
};
enum answer_failure { ANSWER_FAILURE_NONE, ANSWER_FAILURE_SHAPE, ANSWER_FAILURE_ROUTE, ANSWER_FAILURE_DESCRIPTION };
struct tx_stats {
    GstPromise *pending;
    gint *done;
    gint64 next;
    gboolean discard, baseline, sampled, have_report, advanced;
    guint ssrc, first_seq, highest;
    guint64 first_packet, packets, bytes;
    guint32 packet_delta, byte_delta;
};
enum detector_state { DETECTOR_DISABLED, DETECTOR_QUIET, DETECTOR_VOICE };
struct media {
    GstElement *pipeline, *rtc, *selector, *capture, *pay, *rtp_gate;
    GstPad *silence, *capture_pad;
    GstBus *bus;
    GstWebRTCDataChannel *channel;
    GstRTPHeaderExtension *send_mid, *send_level;
    gpointer vad_dsp;
    gint vad_state;
    gint level_negotiated;
    gboolean level_meta;
    gboolean allow_fec;
    GAsyncQueue *events;
    GPtrArray *tracks;
    GMutex tracks_lock;
    guint serial;
    gint abort, closing;
    gboolean running, answered, ready, active, can_send, playback_failed, output_muted;
    gboolean mic_decided;
    gint64 next_activity;
    gboolean had_activity;
    gboolean tx_enabled, tx_selected, tx_unavailable;
    gint tx_on, tx_samples, tx_signal, tx_packets;
    gint tx_active, tx_observed;
    guint8 tx_direction;
    struct tx_stats tx;
    enum answer_failure answer_failure;
};

/* Session totals only, while a manually selected input is active. The RTP
 * probe counts buffers, never maps packets. No audio leaves the raw probe. */
static void tx_measure(GstBuffer *buf, gint *observed, gint *active) {
    GstMapInfo map;
    if (buf && gst_buffer_map(buf, &map, GST_MAP_READ)) {
        if (map.size >= 2 && !(map.size % 2) && g_atomic_int_get(observed) < G_MAXINT) {
            g_atomic_int_inc(observed);
            for (gsize n = 0; n < map.size; n += 2) {
                gint sample = (gint16)GST_READ_UINT16_LE(map.data + n);
                if (ABS(sample) > 128) { g_atomic_int_inc(active); break; }
            }
        }
        gst_buffer_unmap(buf, &map);
    }
}

static GstPadProbeReturn tx_raw(GstPad *pad, GstPadProbeInfo *info, gpointer user) {
    (void)pad;
    struct media *m = user;
    if (g_atomic_int_get(&m->tx_on) && !g_atomic_int_get(&m->tx_signal))
        tx_measure(GST_PAD_PROBE_INFO_BUFFER(info), &m->tx_samples, &m->tx_signal);
    return GST_PAD_PROBE_OK;
}

static GstPadProbeReturn tx_encoder(GstPad *pad, GstPadProbeInfo *info, gpointer user) {
    (void)pad;
    struct media *m = user;
    if (g_atomic_int_get(&m->tx_on))
        tx_measure(GST_PAD_PROBE_INFO_BUFFER(info), &m->tx_observed, &m->tx_active);
    return GST_PAD_PROBE_OK;
}

static GstPadProbeReturn tx_rtp(GstPad *pad, GstPadProbeInfo *info, gpointer user) {
    (void)pad;
    struct media *m = user;
    if (g_atomic_int_get(&m->tx_on)) {
        guint count = GST_PAD_PROBE_INFO_TYPE(info) & GST_PAD_PROBE_TYPE_BUFFER_LIST
            ? gst_buffer_list_length(GST_PAD_PROBE_INFO_BUFFER_LIST(info)) : 1;
        gint current = g_atomic_int_get(&m->tx_packets);
        g_atomic_int_set(&m->tx_packets, current + MIN(count, (guint)(G_MAXINT - current)));
    }
    return GST_PAD_PROBE_OK;
}

static void tx_attach(struct media *m) {
    if (!m->tx_enabled) return;
    GstPad *pad = gst_element_get_static_pad(m->rtp_gate, "src");
    if (!pad || !gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_BUFFER | GST_PAD_PROBE_TYPE_BUFFER_LIST,
                                    tx_rtp, m, NULL)) m->tx_unavailable = TRUE;
    if (pad) gst_object_unref(pad);
    GstElement *encoder = gst_bin_get_by_name(GST_BIN(m->pipeline), "party_encoder");
    pad = encoder ? gst_element_get_static_pad(encoder, "sink") : NULL;
    if (pad) {
        gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_BUFFER, tx_encoder, m, NULL);
        gst_object_unref(pad);
    }
    if (encoder) gst_object_unref(encoder);
}

/* One best-effort local datagram after shutdown, outside the media protocol. */
static void tx_summary(struct media *m) {
    if (!m->tx_enabled || m->tx_unavailable) return;
    const gchar *home = g_getenv("HOME");
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    if (!home || strlen(home) + sizeof("/tx.sock") > sizeof(address.sun_path)) return;
    g_snprintf(address.sun_path, sizeof(address.sun_path), "%s/tx.sock", home);
    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return;
    guint8 data[23] = { !m->tx_selected ? 0 : g_atomic_int_get(&m->tx_signal) ? 3 :
                       g_atomic_int_get(&m->tx_samples) ? 2 : 1 };
    guint32 count = GUINT32_TO_LE((guint32)g_atomic_int_get(&m->tx_packets));
    memcpy(data + 1, &count, sizeof(count));
    data[5] = m->tx_direction;
    data[6] = m->tx.advanced ? 2 : m->tx.sampled ? 1 : 0;
    guint32 totals[] = { GUINT32_TO_LE((guint32)g_atomic_int_get(&m->tx_active)),
                         GUINT32_TO_LE((guint32)g_atomic_int_get(&m->tx_observed)),
                         GUINT32_TO_LE(m->tx.packet_delta), GUINT32_TO_LE(m->tx.byte_delta) };
    memcpy(data + 7, totals, sizeof(totals));
    (void)sendto(fd, data, sizeof(data), MSG_DONTWAIT | MSG_NOSIGNAL,
                 (struct sockaddr *)&address, sizeof(address));
    close(fd);
}

static JsonObject *event(const char *kind) {
    JsonObject *o = json_object_new();
    json_object_set_string_member(o, "event", kind);
    return o;
}

static JsonObject *failure_event(const struct media *m) {
    if (m->playback_failed) return event("playback-unavailable");
    const char *kind = NULL;
    switch (m->answer_failure) {
    case ANSWER_FAILURE_SHAPE: kind = "shape"; break;
    case ANSWER_FAILURE_ROUTE: kind = "route"; break;
    case ANSWER_FAILURE_DESCRIPTION: kind = "description"; break;
    case ANSWER_FAILURE_NONE: break;
    }
    if (!kind) return event("failed");
    JsonObject *o = event("failed-answer");
    json_object_set_string_member(o, "kind", kind);
    return o;
}

/* Consumes the object. Never block capture/lifecycle on an abandoned pipe. */
static gboolean emit(JsonObject *o) {
    JsonNode *node = json_node_new(JSON_NODE_OBJECT);
    json_node_take_object(node, o);
    JsonGenerator *generator = json_generator_new();
    json_generator_set_root(generator, node);
    gsize len = 0;
    gchar *data = json_generator_to_data(generator, &len);
    g_object_unref(generator);
    json_node_free(node);
    gboolean ok = data && len + 1 <= MAX_FRAME;
    if (ok) {
        data[len++] = '\n';
        const gint64 end = g_get_monotonic_time() + 300 * G_TIME_SPAN_MILLISECOND;
        for (gsize sent = 0; sent < len;) {
            if (g_get_monotonic_time() >= end) { ok = FALSE; break; }
            ssize_t n = write(STDOUT_FILENO, data + sent, len - sent);
            if (n > 0) { sent += (gsize)n; continue; }
            if (n < 0 && errno == EINTR) continue;
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                struct pollfd fd = { .fd = STDOUT_FILENO, .events = POLLOUT };
                (void)poll(&fd, 1, 15);
                continue;
            }
            ok = FALSE;
            break;
        }
    }
    g_free(data);
    return ok;
}

static void post(struct media *m, JsonObject *o) {
    g_async_queue_lock(m->events);
    if (g_atomic_int_get(&m->closing) || g_async_queue_length_unlocked(m->events) >= 32) {
        json_object_unref(o);
        if (!g_atomic_int_get(&m->closing)) g_atomic_int_set(&m->abort, 1);
    } else {
        g_async_queue_push_unlocked(m->events, o);
    }
    g_async_queue_unlock(m->events);
}

static const gchar *text(JsonObject *o, const char *name, gsize max) {
    JsonNode *n = json_object_get_member(o, name);
    if (!n || !JSON_NODE_HOLDS_VALUE(n) || json_node_get_value_type(n) != G_TYPE_STRING) return NULL;
    const gchar *s = json_node_get_string(n);
    return s && *s && strlen(s) <= max ? s : NULL;
}
static gboolean flag(JsonObject *o, const char *name, gboolean *value) {
    JsonNode *n = json_object_get_member(o, name);
    if (!n || !JSON_NODE_HOLDS_VALUE(n) || json_node_get_value_type(n) != G_TYPE_BOOLEAN) return FALSE;
    *value = json_node_get_boolean(n);
    return TRUE;
}
static gint64 integer(JsonObject *o, const char *name) {
    JsonNode *n = json_object_get_member(o, name);
    return n && JSON_NODE_HOLDS_VALUE(n) && json_node_get_value_type(n) == G_TYPE_INT64 ? json_node_get_int(n) : -1;
}
static gboolean mid_valid(const gchar *mid) {
    if (!mid || !*mid || strlen(mid) > 128) return FALSE;
    for (const gchar *p = mid; *p; ++p) {
        if (!g_ascii_isalnum(*p) && *p != '-' && *p != '_' && *p != '.') return FALSE;
    }
    return TRUE;
}

static JsonObject *track_event(const char *kind, const struct track *t) {
    JsonObject *o = event(kind);
    json_object_set_string_member(o, "mid", t->mid);
    json_object_set_int_member(o, "track", t->serial);
    return o;
}

#ifdef NEXUS_MEDIA_TEST
static void decoded(GstElement *sink, GstBuffer *buffer, GstPad *pad, struct track *t) {
    (void)sink; (void)buffer; (void)pad;
    g_atomic_int_inc(&t->decoded);
}
#endif

/* A pad owns its probe state, not the shorter-lived roster entry. A gate
 * reset invalidates in-flight measurements. Never retain PCM or levels. */
struct activity { gint generation, hit, at; };
static GstPadProbeReturn measure_activity(GstPad *pad, GstPadProbeInfo *info, gpointer user) {
    struct activity *a = user;
    gint generation = g_atomic_int_get(&a->generation);
    GstBuffer *buf = GST_PAD_PROBE_INFO_BUFFER(info);
    if (!buf || GST_BUFFER_FLAG_IS_SET(buf, GST_BUFFER_FLAG_GAP)) return GST_PAD_PROBE_OK;
    GstCaps *caps = gst_pad_get_current_caps(pad);
    if (!caps) return GST_PAD_PROBE_OK;
    gboolean s16 = !g_strcmp0(gst_structure_get_string(gst_caps_get_structure(caps, 0), "format"), "S16LE");
    gst_caps_unref(caps);
    GstMapInfo map;
    if (s16 && gst_buffer_map(buf, &map, GST_MAP_READ)) {
        guint64 sum = 0;
        gsize n = map.size / 2;
        for (gsize i = 0; i < n; ++i) {
            gint sample = (gint16)GST_READ_UINT16_LE(map.data + 2*i);
            sum += sample * sample;
        }
        gst_buffer_unmap(buf, &map);
        if (n && sum > n * 300ULL * 300) {
            g_atomic_int_set(&a->at, (gint)(g_get_monotonic_time()/1000));
            g_atomic_int_set(&a->hit, generation);
        }
    }
    return GST_PAD_PROBE_OK;
}
static void attach_activity(GstPad *pad) {
    if (!pad) return;
    struct activity *a = g_new0(struct activity, 1);
    a->generation = 1;
    g_object_set_data_full(G_OBJECT(pad), "party-meter", a, g_free);
    gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_BUFFER, measure_activity, a, NULL);
}
static void reset_activity(GstPad *pad) {
    struct activity *a = pad ? g_object_get_data(G_OBJECT(pad), "party-meter") : NULL;
    if (a) g_atomic_int_inc(&a->generation);
}
static gboolean recent(GstPad *pad, gint64 now) {
    struct activity *a = pad ? g_object_get_data(G_OBJECT(pad), "party-meter") : NULL;
    return a && g_atomic_int_get(&a->generation) == g_atomic_int_get(&a->hit) &&
        (guint32)(now/1000) - (guint32)g_atomic_int_get(&a->at) < 225;
}
static gboolean report_activity(struct media *m) {
    gint64 now = g_get_monotonic_time();
    if (!m->active || now < m->next_activity) return TRUE;
    m->next_activity = now + 100000;
    gboolean own = recent(m->capture_pad, now);
    guint ids[RECV_SLOTS], count = 0;
    g_mutex_lock(&m->tracks_lock);
    for (guint i = 0; i < m->tracks->len && count < RECV_SLOTS; ++i) {
        struct track *t = g_ptr_array_index(m->tracks, i);
        if (t->live && t->granted && !m->output_muted && recent(t->meter, now)) ids[count++] = t->serial;
    }
    g_mutex_unlock(&m->tracks_lock);
    if (!own && !count && !m->had_activity) return TRUE;
    m->had_activity = own || count;
    JsonObject *o = event("speaking");
    JsonArray *tracks = json_array_new();
    for (guint i = 0; i < count; ++i) json_array_add_int_element(tracks, ids[i]);
    json_object_set_array_member(o, "tracks", tracks);
    json_object_set_boolean_member(o, "self", own);
    return emit(o);
}

static void recv_pad(GstElement *rtc, GstPad *pad, struct media *m) {
    (void)rtc;
    if (GST_PAD_DIRECTION(pad) != GST_PAD_SRC || g_atomic_int_get(&m->closing)) return;
    GstWebRTCRTPTransceiver *transceiver = NULL;
    gchar *mid = NULL;
    guint line = G_MAXUINT;
    g_object_get(pad, "transceiver", &transceiver, NULL);
    if (transceiver) {
        g_object_get(transceiver, "mid", &mid, "mlineindex", &line, NULL);
        gst_object_unref(transceiver);
    }
    if (!mid_valid(mid) || line >= RECV_SLOTS) {
        g_free(mid);
        g_atomic_int_set(&m->abort, 1);
        return;
    }
    GError *error = NULL;
    /* Keep queue's bounded defaults. Dropping RTP after the jitter buffer
     * when the clocked sink waits for playout breaks Opus continuity. */
    GstElement *bin = gst_parse_bin_from_description(
        "queue ! "
        "rtpopusdepay ! opusdec plc=true ! audioconvert ! audioresample ! "
        "valve name=gate drop=true drop-mode=forward-sticky-events ! "
        "valve name=output drop=false drop-mode=forward-sticky-events ! " PLAYBACK, TRUE, &error);
    if (!bin || error) {
        if (bin) gst_object_unref(bin);
        g_clear_error(&error);
        g_free(mid);
        g_atomic_int_set(&m->abort, 1);
        return;
    }
    struct track *t = g_new0(struct track, 1);
    t->source = gst_object_ref(pad);
    t->gate = gst_bin_get_by_name(GST_BIN(bin), "gate");
    t->output = gst_bin_get_by_name(GST_BIN(bin), "output");
    t->mid = mid;
    t->live = TRUE;
    t->installing = TRUE;
    t->sink = gst_bin_get_by_name(GST_BIN(bin), "playback");
    if (t->sink) t->meter = gst_element_get_static_pad(t->sink, "sink");
    attach_activity(t->meter);
#ifdef NEXUS_MEDIA_TEST
    if (t->sink) g_signal_connect(t->sink, "handoff", G_CALLBACK(decoded), t);
#endif
    g_mutex_lock(&m->tracks_lock);
    gboolean unique = t->sink && t->output && m->tracks->len < RECV_SLOTS * 2 && m->serial < G_MAXINT;
    for (guint i = 0; i < m->tracks->len; ++i) {
        struct track *other = g_ptr_array_index(m->tracks, i);
        if (other->live && !strcmp(other->mid, mid)) unique = FALSE;
    }
    gboolean added = unique && t->gate && gst_bin_add(GST_BIN(m->pipeline), bin);
    if (added) {
        t->bin = bin;
        t->serial = ++m->serial;
        g_object_set(t->output, "drop", m->output_muted, NULL);
        g_ptr_array_add(m->tracks, t);
    }
    g_mutex_unlock(&m->tracks_lock);
    if (!added) {
        gst_object_unref(bin);
        gst_object_unref(t->source);
        if (t->gate) gst_object_unref(t->gate);
        if (t->output) gst_object_unref(t->output);
        if (t->sink) gst_object_unref(t->sink);
        if (t->meter) gst_object_unref(t->meter);
        g_free(t->mid);
        g_free(t);
        g_atomic_int_set(&m->abort, 1);
        return;
    }
    GstPad *sink_pad = gst_element_get_static_pad(bin, "sink");
    gboolean linked = sink_pad && gst_element_sync_state_with_parent(bin) && gst_pad_link(pad, sink_pad) == GST_PAD_LINK_OK;
    if (sink_pad) gst_object_unref(sink_pad);
    g_mutex_lock(&m->tracks_lock);
    // pad-removed can run while the branch is being attached. Finish holding
    // the slot before it can be reaped, and publish only a still-live track.
    if (t->live) {
        if (linked) post(m, track_event("track", t));
        else g_atomic_int_set(&m->abort, 1);
    }
    t->installing = FALSE;
    g_mutex_unlock(&m->tracks_lock);
}

static void recv_removed(GstElement *rtc, GstPad *pad, struct media *m) {
    (void)rtc;
    g_mutex_lock(&m->tracks_lock);
    for (guint i = 0; i < m->tracks->len; ++i) {
        struct track *t = g_ptr_array_index(m->tracks, i);
        if (t->source == pad && t->live) {
            g_object_set(t->gate, "drop", TRUE, NULL);
            t->live = FALSE;
            if (!t->installing && !g_atomic_int_get(&m->closing)) post(m, track_event("track-removed", t));
            break;
        }
    }
    g_mutex_unlock(&m->tracks_lock);
}

static void reap_tracks(struct media *m, gboolean all) {
    for (;;) {
        struct track *t = NULL;
        g_mutex_lock(&m->tracks_lock);
        for (guint i = 0; i < m->tracks->len; ++i) {
            struct track *candidate = g_ptr_array_index(m->tracks, i);
            if (all || (!candidate->live && !candidate->installing)) {
                t = g_ptr_array_steal_index_fast(m->tracks, i);
                break;
            }
        }
        g_mutex_unlock(&m->tracks_lock);
        if (!t) break;
        gst_element_set_state(t->bin, GST_STATE_NULL);
        gst_bin_remove(GST_BIN(m->pipeline), t->bin);
        gst_object_unref(t->gate);
        gst_object_unref(t->output);
        if (t->meter) gst_object_unref(t->meter);
        gst_object_unref(t->sink);
        gst_object_unref(t->source);
        g_free(t->mid);
        g_free(t);
    }
}

static void relay_message(GstWebRTCDataChannel *channel, const gchar *message, struct media *m) {
    (void)channel;
    if (!message || strnlen(message, MAX_CONTROL + 1) > MAX_CONTROL || !g_utf8_validate(message, -1, NULL)) {
        g_atomic_int_set(&m->abort, 1);
        return;
    }
    JsonObject *o = event("relay");
    json_object_set_string_member(o, "text", message);
    post(m, o);
}
static void channel_closed(GstWebRTCDataChannel *channel, struct media *m) {
    (void)channel;
    if (!g_atomic_int_get(&m->closing)) g_atomic_int_set(&m->abort, 1);
}
static void channel_error(GstWebRTCDataChannel *channel, GError *error, struct media *m) {
    (void)error;
    channel_closed(channel, m);
}

static gboolean reply_ok(GstPromise *p) {
    if (gst_promise_wait(p) != GST_PROMISE_RESULT_REPLIED) return FALSE;
    const GstStructure *reply = gst_promise_get_reply(p);
    return !reply || !gst_structure_has_field(reply, "error");
}
static gboolean apply_description(GstElement *rtc, const char *action, GstWebRTCSessionDescription *sdp) {
    GstPromise *p = gst_promise_new();
    g_signal_emit_by_name(rtc, action, sdp, p);
    gboolean ok = reply_ok(p);
    gst_promise_unref(p);
    return ok;
}

static GstBusSyncReply detector_message(GstBus *bus, GstMessage *message, gpointer media) {
    (void)bus;
    struct media *m = media;
    if (GST_MESSAGE_TYPE(message) != GST_MESSAGE_ELEMENT ||
        GST_MESSAGE_SRC(message) != g_atomic_pointer_get(&m->vad_dsp)) return GST_BUS_PASS;
    const GstStructure *event = gst_message_get_structure(message);
    gboolean voice = FALSE;
    if (!event || !gst_structure_has_name(event, "voice-activity") ||
        !gst_structure_get_boolean(event, "stream-has-voice", &voice)) return GST_BUS_PASS;
    gint previous;
    do {
        previous = g_atomic_int_get(&m->vad_state);
        if (previous == DETECTOR_DISABLED) break;
    } while (!g_atomic_int_compare_and_exchange(&m->vad_state, previous,
        voice ? DETECTOR_VOICE : DETECTOR_QUIET));
    return GST_BUS_PASS;
}

static void disable_detector(struct media *m) {
    g_atomic_int_set(&m->vad_state, DETECTOR_DISABLED);
    g_atomic_pointer_set(&m->vad_dsp, NULL);
}

static GstPadProbeReturn hold_detector_state(GstPad *pad, GstPadProbeInfo *info, gpointer media) {
    (void)pad;
    struct media *m = media;
    if (!g_atomic_int_get(&m->level_negotiated)) return GST_PAD_PROBE_OK;
    GstBuffer *buffer = GST_PAD_PROBE_INFO_BUFFER(info);
    GstAudioLevelMeta *level = buffer ? gst_buffer_get_audio_level_meta(buffer) : NULL;
    /* webrtcdsp annotates the first buffer at a transition, not the whole
     * active period. Carry its actual state without changing the level. */
    gint state = g_atomic_int_get(&m->vad_state);
    if (level && (level->voice_activity != (state == DETECTOR_VOICE) ||
                  (state == DETECTOR_DISABLED && level->level != 127))) {
        buffer = gst_buffer_make_writable(buffer);
        GST_PAD_PROBE_INFO_DATA(info) = buffer;
        level = gst_buffer_get_audio_level_meta(buffer);
        if (level) {
            state = g_atomic_int_get(&m->vad_state);
            level->voice_activity = state == DETECTOR_VOICE;
            /* Older level elements report a nonzero floor for digital silence. */
            if (state == DETECTOR_DISABLED) level->level = 127;
        }
    }
    return GST_PAD_PROBE_OK;
}

static GstRTPHeaderExtension *prepare_send_level(GstCaps *attributes) {
    /* A runtime without either component must still support ordinary audio. */
    g_autoptr(GstElement) dsp = gst_element_factory_make("webrtcdsp", NULL);
    if (!dsp || !g_object_class_find_property(G_OBJECT_GET_CLASS(dsp), "voice-detection")) return NULL;
    g_autoptr(GstRTPHeaderExtension) ext = gst_rtp_header_extension_create_from_uri(RTP_LEVEL_URI);
    if (!ext) return NULL;
    if (g_object_is_floating(ext)) gst_object_ref_sink(ext);
    gst_rtp_header_extension_set_id(ext, 2);
    gst_rtp_header_extension_set_direction(ext, GST_RTP_HEADER_EXTENSION_DIRECTION_SENDONLY);
    if (!gst_rtp_header_extension_set_caps_from_attributes_helper(ext, attributes, "vad=on") ||
        !gst_rtp_header_extension_set_attributes_from_caps(ext, attributes)) return NULL;
    gboolean vad = FALSE;
    g_object_get(ext, "vad", &vad, NULL);
    return vad ? g_steal_pointer(&ext) : NULL;
}

static gboolean start(struct media *m) {
    if (m->pipeline) return FALSE;
    GError *error = NULL;
    g_autoptr(GstCaps) level_attributes = gst_caps_new_empty_simple("application/x-rtp");
    g_autoptr(GstElement) level = gst_element_factory_make("level", NULL);
    m->level_meta = level && g_object_class_find_property(G_OBJECT_GET_CLASS(level), "audio-level-meta");
    if (m->level_meta) m->send_level = prepare_send_level(level_attributes);
    g_autofree gchar *description = g_strdup_printf("webrtcbin name=rtc bundle-policy=max-bundle "
        "input-selector name=send sync-streams=true drop-backwards=true ! queue ! opusenc name=party_encoder audio-type=voice frame-size=20 ! "
        "rtpopuspay name=party_pay auto-header-extension=false pt=111 ! capsfilter name=outcaps caps=" OPUS_CAPS ",a-mid=(string)15 ! "
        "valve name=rtp_gate drop=true drop-mode=forward-sticky-events "
        "audiotestsrc is-live=true wave=silence ! " AUDIO_CAPS " ! %ssend.",
        m->level_meta ? LEVEL_STAGE : "");
    m->pipeline = gst_parse_launch(description, &error);
    if (!m->pipeline || error) { g_clear_error(&error); return FALSE; }
    m->rtc = gst_bin_get_by_name(GST_BIN(m->pipeline), "rtc");
    m->selector = gst_bin_get_by_name(GST_BIN(m->pipeline), "send");
    m->pay = gst_bin_get_by_name(GST_BIN(m->pipeline), "party_pay");
    m->rtp_gate = gst_bin_get_by_name(GST_BIN(m->pipeline), "rtp_gate");
    m->silence = m->selector ? gst_element_get_static_pad(m->selector, "sink_0") : NULL;
    m->bus = gst_element_get_bus(m->pipeline);
    if (!m->rtc || !m->selector || !m->silence || !m->bus || !m->pay || !m->rtp_gate) return FALSE;
    if (m->send_level) {
        g_autoptr(GstElement) opus = gst_bin_get_by_name(GST_BIN(m->pipeline), "party_encoder");
        g_autoptr(GstPad) sink = opus ? gst_element_get_static_pad(opus, "sink") : NULL;
        if (!sink || !gst_pad_add_probe(sink, GST_PAD_PROBE_TYPE_BUFFER, hold_detector_state, m, NULL)) return FALSE;
        gst_bus_set_sync_handler(m->bus, detector_message, m, NULL);
    }
    tx_attach(m);
    g_object_set(m->selector, "active-pad", m->silence, NULL);
    /* Ask webrtcbin for decimal audio MIDs before it generates the offer.
     * Rewriting SDP afterwards breaks pending transceiver lookup on newer
     * GStreamer. Keep the data channel and remote route checks untouched. */
    m->send_mid = gst_rtp_header_extension_create_from_uri(RTP_MID_URI);
    if (m->send_mid) {
        g_autofree gchar *mid = g_strdup_printf("%u", RECV_SLOTS);
        if (g_object_is_floating(m->send_mid)) gst_object_ref_sink(m->send_mid);
        gst_rtp_header_extension_set_id(m->send_mid, 1);
        g_object_set(m->send_mid, "mid", mid, NULL);
    }
    for (guint i = 0; i < RECV_SLOTS; ++i) {
        GstCaps *caps = gst_caps_from_string(OPUS_CAPS);
        if (!caps) return FALSE;
        gchar value[12];
        g_snprintf(value, sizeof value, "%u", i);
        /* RFC 7587: even mono Opus is signalled as opus/48000/2. */
        gst_caps_set_simple(caps, "encoding-params", G_TYPE_STRING, "2",
            "a-mid", G_TYPE_STRING, value, NULL);
        if (m->send_mid) gst_caps_set_simple(caps, "extmap-1", G_TYPE_STRING, RTP_MID_URI, NULL);
        GstWebRTCRTPTransceiver *t = NULL;
        g_signal_emit_by_name(m->rtc, "add-transceiver", GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_RECVONLY, caps, &t);
        gst_caps_unref(caps);
        if (!t) return FALSE;
        gst_object_unref(t);
    }
    GstElement *outcaps = gst_bin_get_by_name(GST_BIN(m->pipeline), "outcaps");
    if (outcaps) {
        GstCaps *caps = NULL;
        g_object_get(outcaps, "caps", &caps, NULL);
        caps = gst_caps_make_writable(caps);
        gst_caps_set_simple(caps, "useinbandfec", G_TYPE_STRING, "1", NULL);
        if (m->send_mid) gst_caps_set_simple(caps, "extmap-1", G_TYPE_STRING, RTP_MID_URI, NULL);
        if (m->send_level) gst_caps_set_value(caps, "extmap-2",
            gst_structure_get_value(gst_caps_get_structure(level_attributes, 0), "extmap-2"));
        g_object_set(outcaps, "caps", caps, NULL);
        gst_caps_unref(caps);
    }
    GstPad *src = gst_element_get_static_pad(m->rtp_gate, "src");
    GstPad *out = gst_element_request_pad_simple(m->rtc, "sink_15");
    GstWebRTCRTPTransceiver *t = NULL;
    if (src && out && gst_pad_link(src, out) == GST_PAD_LINK_OK) g_object_get(out, "transceiver", &t, NULL);
    if (src) gst_object_unref(src);
    if (out) gst_object_unref(out);
    if (outcaps) gst_object_unref(outcaps);
    if (!t) return FALSE;
    g_object_set(t, "direction", GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_SENDONLY, NULL);
    gst_object_unref(t);
    g_signal_connect(m->rtc, "pad-added", G_CALLBACK(recv_pad), m);
    g_signal_connect(m->rtc, "pad-removed", G_CALLBACK(recv_removed), m);
    if (gst_element_set_state(m->pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) return FALSE;
    GstStructure *options = gst_structure_new("application/data-channel", "ordered", G_TYPE_BOOLEAN,
        TRUE, "protocol", G_TYPE_STRING, "controlV1", NULL);
    g_signal_emit_by_name(m->rtc, "create-data-channel", "control", options, &m->channel);
    gst_structure_free(options);
    if (!m->channel) return FALSE;
    g_signal_connect(m->channel, "on-close", G_CALLBACK(channel_closed), m);
    g_signal_connect(m->channel, "on-error", G_CALLBACK(channel_error), m);
    g_signal_connect(m->channel, "on-message-string", G_CALLBACK(relay_message), m);
    GstPromise *p = gst_promise_new();
    g_signal_emit_by_name(m->rtc, "create-offer", NULL, p);
    GstWebRTCSessionDescription *offer = NULL;
    if (reply_ok(p) && gst_promise_get_reply(p))
        gst_structure_get(gst_promise_get_reply(p), "offer", GST_TYPE_WEBRTC_SESSION_DESCRIPTION, &offer, NULL);
    gst_promise_unref(p);
    if (!offer) return FALSE;
    gchar *serialized = apply_description(m->rtc, "set-local-description", offer) ? gst_sdp_message_as_text(offer->sdp) : NULL;
    gst_webrtc_session_description_free(offer);
    if (!serialized || strlen(serialized) > MAX_SDP || !g_str_has_prefix(serialized, "v=0\r\n")) {
        g_free(serialized);
        return FALSE;
    }
    JsonObject *o = event("offer");
    json_object_set_string_member(o, "sdp", serialized);
    g_free(serialized);
    return emit(o);
}

static gboolean valid_answer(const GstSDPMessage *answer) {
    if (gst_sdp_message_medias_len(answer) != RECV_SLOTS + 2) return FALSE;
    for (guint i = 0; i < RECV_SLOTS + 2; ++i) {
        const GstSDPMedia *line = gst_sdp_message_get_media(answer, i);
        const char *kind = i == RECV_SLOTS + 1 ? "application" : "audio";
        if (g_strcmp0(gst_sdp_media_get_media(line), kind) ||
            !mid_valid(gst_sdp_media_get_attribute_val(line, "mid"))) return FALSE;
    }
    return TRUE;
}

/* A normalized string needs one exact, unambiguous answer MID, not just a
 * matching first attribute. The usual numeric and MID-only paths are unchanged. */
static gboolean unique_answer_mid(const GstSDPMessage *answer, guint index, const gchar *mid) {
    if (!mid_valid(mid)) return FALSE;
    guint matches = 0;
    for (guint n = 0; n < RECV_SLOTS + 2; ++n) {
        const GstSDPMedia *line = gst_sdp_message_get_media(answer, n);
        guint attributes = 0;
        for (guint i = 0; i < gst_sdp_media_attributes_len(line); ++i) {
            const GstSDPAttribute *attribute = gst_sdp_media_get_attribute(line, i);
            if (g_strcmp0(attribute->key, "mid")) continue;
            ++attributes;
            if (!g_strcmp0(attribute->value, mid)) {
                if (n != index || ++matches != 1) return FALSE;
            }
        }
        if (n == index && attributes != 1) return FALSE;
    }
    return matches == 1;
}

static gboolean fail_answer(struct media *m, enum answer_failure failure) {
    m->answer_failure = failure;
    return FALSE;
}

static gboolean send_extension_negotiated(const GstSDPMessage *msg, const gchar *number,
                                          const gchar *wanted_uri, const gchar *required_attribute) {
    g_autofree gchar *mid = g_strdup_printf("%u", RECV_SLOTS);
    const GstSDPMedia *line = gst_sdp_message_get_media(msg, RECV_SLOTS);
    if (!gst_sdp_media_get_port(line) || !unique_answer_mid(msg, RECV_SLOTS, mid)) return FALSE;
    guint id_matches = 0, uri_matches = 0;
    gboolean usable = FALSE;
    for (guint i = 0; i < gst_sdp_media_attributes_len(line); ++i) {
        const GstSDPAttribute *attr = gst_sdp_media_get_attribute(line, i);
        if (!g_strcmp0(attr->key, "sendonly") || !g_strcmp0(attr->key, "inactive")) return FALSE;
        if (g_strcmp0(attr->key, "extmap") || !attr->value) continue;
        const gchar *space = strpbrk(attr->value, " \t");
        if (!space) continue;
        g_autofree gchar *id = g_strndup(attr->value, space - attr->value);
        gchar *direction = strchr(id, '/');
        if (direction) *direction++ = '\0';
        const gchar *uri = space + strspn(space, " \t");
        const gsize uri_len = strcspn(uri, " \t");
        gboolean same_uri = uri_len == strlen(wanted_uri) && !strncmp(uri, wanted_uri, uri_len);
        if (same_uri) ++uri_matches;
        if (strcmp(id, number)) continue;
        ++id_matches;
        const gchar *attributes = uri + uri_len + strspn(uri + uri_len, " \t");
        usable = same_uri &&
            (!direction || !strcmp(direction, "recvonly") || !strcmp(direction, "sendrecv")) &&
            (!required_attribute || !*attributes || !strcmp(attributes, required_attribute));
    }
    return id_matches == 1 && uri_matches == 1 && usable;
}

static gboolean send_mid_negotiated(const GstSDPMessage *msg) {
    return send_extension_negotiated(msg, "1", RTP_MID_URI, NULL);
}

/* Only the remote receiver's Opus parameters apply to this encoder.
 * Do not infer consent to redundancy from another bundled track. */
static gboolean receiver_accepts_fec(const GstSDPMessage *msg) {
    const GstSDPMedia *line = gst_sdp_message_get_media(msg, RECV_SLOTS);
    if (!gst_sdp_media_get_port(line) || !unique_answer_mid(msg, RECV_SLOTS, "15")) return FALSE;
    guint payloads = 0, mappings = 0, formats = 0, parameters = 0;
    for (guint i = 0; i < gst_sdp_media_formats_len(line); ++i)
        if (!g_strcmp0(gst_sdp_media_get_format(line, i), "111")) ++payloads;
    if (payloads != 1) return FALSE;
    gboolean opus = FALSE, fec = FALSE;
    for (guint i = 0; i < gst_sdp_media_attributes_len(line); ++i) {
        const GstSDPAttribute *attr = gst_sdp_media_get_attribute(line, i);
        if (!strcmp(attr->key, "inactive") || !strcmp(attr->key, "sendonly")) return FALSE;
        if (!attr->value || !g_str_has_prefix(attr->value, "111 ")) continue;
        if (!strcmp(attr->key, "rtpmap")) {
            ++mappings;
            opus = !g_ascii_strcasecmp(attr->value + 4, "opus/48000/2");
        } else if (!strcmp(attr->key, "fmtp")) {
            ++formats;
            g_auto(GStrv) fields = g_strsplit(attr->value + 4, ";", -1);
            for (gchar **p = fields; *p; ++p) {
                g_auto(GStrv) pair = g_strsplit(*p, "=", 2);
                if (!pair[0] || g_ascii_strcasecmp(g_strstrip(pair[0]), "useinbandfec")) continue;
                ++parameters;
                fec = pair[1] && !strcmp(g_strstrip(pair[1]), "1");
            }
        }
    }
    return mappings == 1 && opus && formats == 1 && parameters == 1 && fec;
}

static void voice_fec(struct media *m, gboolean enabled) {
    if (!m->allow_fec) return;
    g_autoptr(GstElement) encoder = gst_bin_get_by_name(GST_BIN(m->pipeline), "party_encoder");
    /* A small initial loss budget, not an observed loss measurement. */
    if (encoder) g_object_set(encoder, "inband-fec", enabled, "packet-loss-percentage", enabled ? 5 : 0, NULL);
}

/* Inspect the existing sender after applying the answer. The requested
 * direction and optional MID header extension do not establish send access. */
static gboolean sender_negotiated(struct media *m) {
    GstPad *pad = gst_element_get_static_pad(m->rtc, "sink_15");
    if (!pad) return FALSE;
    GstWebRTCRTPTransceiver *t = NULL;
    g_object_get(pad, "transceiver", &t, NULL);
    gst_object_unref(pad);
    if (!t) return FALSE;
    GstWebRTCRTPTransceiverDirection direction = GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_NONE;
    g_object_get(t, "current-direction", &direction, NULL);
    gst_object_unref(t);
    if (m->tx_enabled) {
        switch (direction) {
        case GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_INACTIVE: m->tx_direction = 1; break;
        case GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_RECVONLY: m->tx_direction = 2; break;
        case GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_SENDONLY: m->tx_direction = 3; break;
        case GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_SENDRECV: m->tx_direction = 4; break;
        default: break;
        }
    }
    return direction == GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_SENDONLY ||
           direction == GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_SENDRECV;
}

static gboolean answer(struct media *m, JsonObject *o) {
    if (!m->rtc || m->answered) return FALSE;
    JsonNode *node = json_object_get_member(o, "candidates");
    JsonArray *rows = node && JSON_NODE_HOLDS_ARRAY(node) ? json_node_get_array(node) : NULL;
    const gchar *sdp = text(o, "sdp", MAX_SDP);
    if (!rows || json_array_get_length(rows) > 128 || !sdp || !g_str_has_prefix(sdp, "v=0\r\n"))
        return fail_answer(m, ANSWER_FAILURE_SHAPE);
    GstSDPMessage *msg = NULL;
    if (gst_sdp_message_new_from_text(sdp, &msg) != GST_SDP_OK || !msg)
        return fail_answer(m, ANSWER_FAILURE_SHAPE);
    if (!valid_answer(msg)) { gst_sdp_message_free(msg); return fail_answer(m, ANSWER_FAILURE_SHAPE); }
    const gchar *candidate[128];
    guint indices[128], count = json_array_get_length(rows);
    for (guint i = 0; i < count; ++i) {
        JsonNode *row = json_array_get_element(rows, i);
        JsonObject *item = row && JSON_NODE_HOLDS_OBJECT(row) ? json_node_get_object(row) : NULL;
        const gchar *c = item ? text(item, "candidate", 4096) : NULL;
        if (!c || strpbrk(c, "\r\n\t")) { gst_sdp_message_free(msg); return fail_answer(m, ANSWER_FAILURE_ROUTE); }
        if (g_str_has_prefix(c, "a=")) c += 2;
        if (!strcmp(c, "end-of-candidates")) { candidate[i] = NULL; continue; }
        gint64 idx = integer(item, "sdpMLineIndex");
        const gchar *mid = text(item, "sdpMid", 128);
        if (json_object_has_member(item, "normalizedMLineIndex")) {
            gboolean normalized = FALSE;
            if (!flag(item, "normalizedMLineIndex", &normalized) || !normalized ||
                idx < 0 || idx >= RECV_SLOTS + 2 || !unique_answer_mid(msg, (guint)idx, mid)) {
                gst_sdp_message_free(msg);
                return fail_answer(m, ANSWER_FAILURE_ROUTE);
            }
        }
        if (idx < 0 && mid) {
            for (guint n = 0; n < RECV_SLOTS + 2; ++n) {
                if (!g_strcmp0(mid, gst_sdp_media_get_attribute_val(gst_sdp_message_get_media(msg, n), "mid"))) {
                    idx = n;
                    break;
                }
            }
        }
        if (!g_str_has_prefix(c, "candidate:") || idx < 0 || idx >= RECV_SLOTS + 2 ||
            (mid && g_strcmp0(mid, gst_sdp_media_get_attribute_val(gst_sdp_message_get_media(msg, (guint)idx), "mid")))) {
            gst_sdp_message_free(msg);
            return fail_answer(m, ANSWER_FAILURE_ROUTE);
        }
        indices[i] = (guint)idx;
        candidate[i] = c;
    }
    /* Forward only sticky caps before the peer declares its supported extension
     * set, so pre-answer RTP cannot queue with the wrong header layout. */
    const gboolean send_level = m->send_level && send_extension_negotiated(msg, "2", RTP_LEVEL_URI, "vad=on");
    g_atomic_int_set(&m->level_negotiated, send_level);
    if (send_level)
        g_signal_emit_by_name(m->pay, "add-extension", m->send_level);
    if (m->send_mid && send_mid_negotiated(msg)) g_signal_emit_by_name(m->pay, "add-extension", m->send_mid);
    m->allow_fec = receiver_accepts_fec(msg);
    GstWebRTCSessionDescription *desc = gst_webrtc_session_description_new(GST_WEBRTC_SDP_TYPE_ANSWER, msg);
    gboolean ok = apply_description(m->rtc, "set-remote-description", desc);
    gst_webrtc_session_description_free(desc);
    if (!ok) return fail_answer(m, ANSWER_FAILURE_DESCRIPTION);
    m->can_send = sender_negotiated(m);
    if (m->rtp_gate && m->can_send) g_object_set(m->rtp_gate, "drop", FALSE, NULL);
    for (guint i = 0; i < count; ++i) {
        if (candidate[i]) g_signal_emit_by_name(m->rtc, "add-ice-candidate", indices[i], candidate[i]);
    }
    m->answered = TRUE;
    return emit(event("answer-applied"));
}

static gboolean send_relay(struct media *m, const gchar *message) {
    if (!m->channel) return FALSE;
    GstWebRTCDataChannelState state;
    guint64 buffered = 0;
    g_object_get(m->channel, "ready-state", &state, "buffered-amount", &buffered, NULL);
    return state == GST_WEBRTC_DATA_CHANNEL_STATE_OPEN && buffered <= 64 * 1024 &&
        gst_webrtc_data_channel_send_string_full(m->channel, message, NULL);
}

static void mute(struct media *m) {
    disable_detector(m);
    if (!m->capture) return;
    voice_fec(m, FALSE);
    if (m->tx_enabled) {
        g_atomic_int_set(&m->tx_on, 0);
        m->tx.discard = TRUE;
        m->tx.baseline = m->tx.have_report = FALSE;
    }
    g_object_set(m->selector, "active-pad", m->silence, NULL);
    gst_element_set_state(m->capture, GST_STATE_NULL);
    gst_element_release_request_pad(m->selector, m->capture_pad);
    gst_object_unref(m->capture_pad);
    gst_bin_remove(GST_BIN(m->pipeline), m->capture);
    m->capture = NULL;
    m->capture_pad = NULL;
}

static GQuark microphone_source(void) {
    return g_quark_from_static_string("nexus-owned-microphone-source");
}

/* AF_UNIX stream admission: enqueue one byte against the owner's SHUT_RD,
 * not a liveness check followed by a queued grant. The socket is never
 * replaced. There are at most three reverse bytes in a helper lifetime. */
static gboolean admit_initial(void) {
    return send(STDIN_FILENO, "!", 1, MSG_DONTWAIT | MSG_NOSIGNAL) == 1;
}

/* Probe only the same Pulse provider used for capture. Creating a NULL-state
 * element exposes its stable Pulse name without connecting a record stream. */
static JsonArray *inputs(void) {
    GstDeviceProvider *provider = gst_device_provider_factory_get_by_name("pulsedeviceprovider");
    if (!provider) return NULL;
    JsonArray *rows = json_array_new();
    GList *devices = gst_device_provider_get_devices(provider);
    for (GList *p = devices; p && json_array_get_length(rows) < 64; p = p->next) {
        GstDevice *dev = p->data;
        if (!gst_device_has_classes(dev, "Audio/Source")) continue;
        GstElement *src = gst_device_create_element(dev, NULL);
        if (!src) continue;
        gchar *id = NULL, *label = gst_device_get_display_name(dev);
        g_object_get(src, "device", &id, NULL);
        GstStructure *props = gst_device_get_properties(dev);
        const char *kind = props ? gst_structure_get_string(props, "device.class") : NULL;
        if (id && *id && strlen(id) <= 255 && !g_str_has_suffix(id, ".monitor") &&
            g_strcmp0(kind, "monitor") && label && *label && strlen(label) <= 512 &&
            g_utf8_validate(label, -1, NULL) && g_utf8_validate(id, -1, NULL)) {
            JsonObject *row = json_object_new();
            json_object_set_string_member(row, "id", id);
            json_object_set_string_member(row, "label", label);
            json_array_add_object_element(rows, row);
        }
        if (props) gst_structure_free(props);
        g_free(label);
        g_free(id);
        gst_object_unref(src);
    }
    g_list_free_full(devices, gst_object_unref);
    gst_object_unref(provider);
    return rows;
}

static gboolean available_input(const char *id) {
    JsonArray *rows = inputs();
    if (!rows) return FALSE;
    guint matches = 0;
    for (guint i = 0; i < json_array_get_length(rows); ++i) {
        JsonObject *row = json_array_get_object_element(rows, i);
        if (!strcmp(json_object_get_string_member(row, "id"), id)) ++matches;
    }
    json_array_unref(rows);
    return matches == 1;
}

static GstPadProbeReturn selected_input(GstPad *pad, GstPadProbeInfo *info, gpointer user) {
    /* A disconnected source can finish its stream before the bus loop
     * handles the resource error. Never end the shared silence encoder. */
    gboolean ended = GST_PAD_PROBE_INFO_TYPE(info) & GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM;
    if (ended && GST_EVENT_TYPE(GST_PAD_PROBE_INFO_EVENT(info)) != GST_EVENT_EOS) return GST_PAD_PROBE_OK;
    GstElement *source = gst_pad_get_parent_element(pad);
    if (!source) return GST_PAD_PROBE_DROP;
    gchar *current = NULL;
    if (!ended && user) g_object_get(source, "current-device", &current, NULL);
    gboolean correct = !ended && g_strcmp0(current, user) == 0;
    if (!correct) GST_ELEMENT_ERROR(source, RESOURCE, NOT_FOUND, ("Selected input disconnected"), (NULL));
    g_free(current);
    gst_object_unref(source);
    return correct ? GST_PAD_PROBE_OK : GST_PAD_PROBE_DROP;
}

static gboolean bind_input(GstElement *source, const char *id) {
    if (id) {
        GstStructure *props = gst_structure_new("props", "node.dont-fallback", G_TYPE_STRING, "true",
            "node.dont-reconnect", G_TYPE_STRING, "true", "node.dont-move", G_TYPE_STRING, "true", NULL);
        g_object_set(source, "device", id, "stream-properties", props, NULL);
        gst_structure_free(props);
    }
    GstPad *pad = gst_element_get_static_pad(source, "src");
    if (!pad) return FALSE;
    gulong probe = gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM | (id ? GST_PAD_PROBE_TYPE_BUFFER : 0),
                                    selected_input, g_strdup(id), g_free);
    gst_object_unref(pad);
    return probe != 0;
}

static gboolean select_microphone(struct media *m, gboolean on, gboolean initial, const char *id) {
    gboolean eligible = !initial || (!m->mic_decided && admit_initial());
    m->mic_decided = TRUE;
    if (!on) mute(m);
    if (eligible && on && m->active && m->can_send && !m->capture && (!id || available_input(id))) {
        GError *error = NULL;
        const gboolean use_detector = g_atomic_int_get(&m->level_negotiated);
        g_autofree gchar *description = g_strdup_printf(CAPTURE " ! audioconvert ! audioresample ! "
            AUDIO_CAPS " ! %s%squeue leaky=downstream max-size-buffers=3 max-size-bytes=0 max-size-time=0",
            m->level_meta ? LEVEL_STAGE : "",
            use_detector ? "webrtcdsp name=party_vad voice-detection=true echo-cancel=false "
                "gain-control=false limiter=false high-pass-filter=false noise-suppression=false ! " : "");
        GstElement *bin = gst_parse_bin_from_description(description, TRUE, &error);
        GstElement *source = bin && !error ? gst_bin_get_by_name(GST_BIN(bin), "nexus-mic-source") : NULL;
        if (source) g_object_set_qdata(G_OBJECT(source), microphone_source(), GINT_TO_POINTER(1));
        if (source && bind_input(source, id) && gst_bin_add(GST_BIN(m->pipeline), bin)) {
            GstPad *src = gst_element_get_static_pad(bin, "src");
            GstPad *dst = gst_element_request_pad_simple(m->selector, "sink_%u");
            g_autoptr(GstElement) dsp = use_detector ? gst_bin_get_by_name(GST_BIN(bin), "party_vad") : NULL;
            if (dsp) {
                g_atomic_pointer_set(&m->vad_dsp, dsp);
                g_atomic_int_set(&m->vad_state, DETECTOR_QUIET);
            }
            /* Serialize admission immediately at source start. If retirement
             * wins during start, leave silence selected and tear down. */
            if ((!use_detector || dsp) && src && dst && gst_pad_link(src, dst) == GST_PAD_LINK_OK &&
                (!initial || admit_initial()) && gst_element_sync_state_with_parent(bin) &&
                (!initial || admit_initial())) {
                m->capture = bin;
                m->capture_pad = dst;
                voice_fec(m, TRUE);
                g_object_set(m->selector, "active-pad", dst, NULL);
                attach_activity(dst);
                if (m->tx_enabled) {
                    m->tx_selected = TRUE;
                    if (!gst_pad_add_probe(dst, GST_PAD_PROBE_TYPE_BUFFER, tx_raw, m, NULL))
                        m->tx_unavailable = TRUE;
                    g_atomic_int_set(&m->tx_on, 1);
                }
            } else {
                disable_detector(m);
                if (dst) { gst_element_release_request_pad(m->selector, dst); gst_object_unref(dst); }
                gst_element_set_state(bin, GST_STATE_NULL);
                gst_bin_remove(GST_BIN(m->pipeline), bin);
            }
            if (src) gst_object_unref(src);
        } else if (bin) {
            gst_object_unref(bin);
        }
        if (source) gst_object_unref(source);
        g_clear_error(&error);
    }
    JsonObject *o = event("microphone");
    json_object_set_boolean_member(o, "on", m->capture != NULL);
    json_object_set_boolean_member(o, "ok", !on || m->capture != NULL);
    return emit(o);
}

static gboolean microphone(struct media *m, gboolean on) {
    return select_microphone(m, on, FALSE, NULL);
}

static gboolean peer(struct media *m, JsonObject *o) {
    const gchar *mid = text(o, "mid", 128);
    gint64 track = integer(o, "track");
    gboolean enable;
    if (!mid_valid(mid) || track <= 0 || !flag(o, "enabled", &enable)) return FALSE;
    gboolean applied = FALSE;
    g_mutex_lock(&m->tracks_lock);
    for (guint i = 0; i < m->tracks->len; ++i) {
        struct track *t = g_ptr_array_index(m->tracks, i);
        if (t->live && t->serial == track && !strcmp(t->mid, mid) && (!enable || m->active)) {
            g_object_set(t->gate, "drop", !enable, NULL);
            t->granted = enable;
            reset_activity(t->meter);
            applied = TRUE;
            break;
        }
    }
    g_mutex_unlock(&m->tracks_lock);
    JsonObject *reply = event("peer");
    json_object_set_int_member(reply, "track", track);
    json_object_set_boolean_member(reply, "applied", applied);
    return emit(reply);
}

static gboolean command(struct media *m, const gchar *line, gsize len) {
    JsonParser *parser = json_parser_new();
    gboolean ok = FALSE;
    if (json_parser_load_from_data(parser, line, (gssize)len, NULL)) {
        JsonNode *root = json_parser_get_root(parser);
        JsonObject *o = root && JSON_NODE_HOLDS_OBJECT(root) ? json_node_get_object(root) : NULL;
        const gchar *op = o ? text(o, "command", 32) : NULL;
        guint keys = o ? json_object_get_size(o) : 0;
        if (op && !strcmp(op, "start") && keys == 1) ok = start(m);
        else if (op && !strcmp(op, "answer")) {
            if (keys == 3) ok = answer(m, o);
            else if (m->rtc && !m->answered) ok = fail_answer(m, ANSWER_FAILURE_SHAPE);
        }
        else if (op && !strcmp(op, "activate") && keys == 1 && m->ready && !m->active) {
            m->active = TRUE;
            ok = emit(event("active"));
        } else if (op && !strcmp(op, "control") && keys == 2 && m->ready) {
            const gchar *message = text(o, "text", MAX_CONTROL);
            ok = message && send_relay(m, message);
        } else if (op && !strcmp(op, "peer") && keys == 4 && m->ready) ok = peer(m, o);
        else if (op && !strcmp(op, "output") && keys == 2) {
            gboolean on;
            if (!flag(o, "on", &on)) ok = FALSE;
            else {
                gboolean applied = m->ready && m->active;
                if (applied) {
                    g_mutex_lock(&m->tracks_lock);
                    m->output_muted = !on;
                    for (guint i = 0; i < m->tracks->len; ++i) {
                        struct track *t = g_ptr_array_index(m->tracks, i);
                        if (t->output) g_object_set(t->output, "drop", m->output_muted, NULL);
                        reset_activity(t->meter);
                    }
                    g_mutex_unlock(&m->tracks_lock);
                }
                JsonObject *reply = event("output");
                json_object_set_boolean_member(reply, "on", on);
                json_object_set_boolean_member(reply, "applied", applied);
                ok = emit(reply);
            }
        }
        else if (op && !strcmp(op, "initial-microphone") && m->active && !m->mic_decided) {
            const char *id = text(o, "device", 255);
            ok = (keys == 1 || (keys == 2 && id)) && select_microphone(m, TRUE, TRUE, id);
        } else if (op && !strcmp(op, "microphone") && keys == 3) {
            gboolean on;
            const char *id = text(o, "device", 255);
            ok = id && flag(o, "on", &on) && on && select_microphone(m, TRUE, FALSE, id);
        } else if (op && !strcmp(op, "microphone") && keys == 2) {
            gboolean on;
            ok = flag(o, "on", &on) && microphone(m, on);
        } else if (op && !strcmp(op, "close") && keys == 1) {
            m->running = FALSE;
            ok = TRUE;
        }
#ifdef NEXUS_MEDIA_TEST
        else if (op && !strcmp(op, "test-decoded") && keys == 1) {
            JsonObject *report = event("test-decoded");
            gint count = 0;
            g_mutex_lock(&m->tracks_lock);
            for (guint i = 0; i < m->tracks->len; ++i) {
                struct track *t = g_ptr_array_index(m->tracks, i);
                count += g_atomic_int_get(&t->decoded);
            }
            g_mutex_unlock(&m->tracks_lock);
            json_object_set_int_member(report, "buffers", count);
            ok = emit(report);
        }
#endif
    }
    g_object_unref(parser);
    return ok;
}

static gboolean current_playback(struct media *m, GstObject *source) {
    gboolean current = FALSE;
    g_mutex_lock(&m->tracks_lock);
    for (guint i = 0; i < m->tracks->len; ++i) {
        struct track *t = g_ptr_array_index(m->tracks, i);
        if (t->live && source == GST_OBJECT(t->sink)) {
            current = TRUE;
            break;
        }
    }
    g_mutex_unlock(&m->tracks_lock);
    return current;
}

static gboolean pump_errors(struct media *m) {
    for (guint i = 0; i < 16; ++i) {
        GstMessage *message = gst_bus_pop_filtered(m->bus, GST_MESSAGE_ERROR | GST_MESSAGE_EOS | GST_MESSAGE_LATENCY);
        if (!message) return TRUE;
        if (GST_MESSAGE_TYPE(message) == GST_MESSAGE_LATENCY) {
            /* Tracks and capture join an already playing pipeline. Redistribute
             * latency here on the control thread, not in a pad callback. */
            gst_message_unref(message);
            gst_bin_recalculate_latency(GST_BIN(m->pipeline));
            continue;
        }
        GstObject *source = GST_MESSAGE_SRC(message);
        gboolean resource_error = FALSE, stream_error = FALSE;
        if (GST_MESSAGE_TYPE(message) == GST_MESSAGE_ERROR && source) {
            GError *error = NULL;
            gst_message_parse_error(message, &error, NULL);
            resource_error = error && error->domain == GST_RESOURCE_ERROR;
            stream_error = error && error->domain == GST_STREAM_ERROR;
            g_clear_error(&error);
        }
        /* pulsesrc may follow a device loss with a stream failure from the
         * removed source. Never attribute that failure to a new source or RX. */
        gboolean owned_mic = source && g_object_get_qdata(G_OBJECT(source), microphone_source());
        gboolean current_mic = owned_mic && m->capture && gst_object_has_as_ancestor(source, GST_OBJECT(m->capture));
        gboolean microphone_error = owned_mic && (resource_error || (stream_error && !current_mic));
        gboolean current_output = resource_error && !microphone_error && current_playback(m, source);
        gst_message_unref(message);
        if (!microphone_error) {
            // Diagnostic only. Do not bypass gates, replace a sink, or recover the session.
            m->playback_failed = current_output;
            return FALSE;
        }
        if (current_mic) {
            /* The silence selector and device teardown precede any status update.
             * An error from a retired input must never touch a replacement. */
            mute(m);
            if (!emit(event("microphone-lost"))) return FALSE;
        }
    }
    return TRUE;
}

/* Only consecutive samples inside one manual window contribute. These are
 * outbound RTP counters, not wire delivery. Never infer loss from missing RR. */
static void tx_update(struct tx_stats *t, guint ssrc, guint seq, const GstStructure *row) {
    guint64 packets, bytes;
    if (!gst_structure_get_uint64(row, "packets-sent", &packets) ||
        !gst_structure_get_uint64(row, "bytes-sent", &bytes)) return;
    if (!t->baseline || ssrc != t->ssrc || packets < t->packets || bytes < t->bytes) {
        t->baseline = TRUE;
        t->have_report = FALSE;
        t->ssrc = ssrc;
        t->first_seq = seq;
        t->first_packet = packets;
    } else {
        t->sampled = TRUE;
        t->packet_delta += MIN(packets - t->packets, G_MAXUINT32 - t->packet_delta);
        t->byte_delta += MIN(bytes - t->bytes, G_MAXUINT32 - t->byte_delta);
    }
    t->packets = packets;
    t->bytes = bytes;
    /* Reject stale reports, ambiguous sequence wraps and missing source data.
     * Require two distinct in-window high-water marks for this sender. */
    const GValue *v = gst_structure_get_value(row, "gst-rtpsource-stats");
    if (!v || !GST_VALUE_HOLDS_STRUCTURE(v) || packets >= 32768 || t->advanced) return;
    const GstStructure *source = gst_value_get_structure(v);
    gboolean have = FALSE;
    guint id, highest;
    if (!gst_structure_get_boolean(source, "have-rb", &have) || !have ||
        !gst_structure_get_uint(source, "rb-ssrc", &id) || id != ssrc ||
        !gst_structure_get_uint(source, "rb-exthighestseq", &highest)) return;
    guint distance = (guint16)(highest - t->first_seq);
    if (!distance || distance > (guint16)(seq - t->first_seq) || distance > packets - t->first_packet) return;
    if (t->have_report && highest > t->highest && highest - t->highest < 32768) t->advanced = TRUE;
    t->highest = highest;
    t->have_report = TRUE;
}

/* The callback owns no media pointer. One outstanding request at most;
 * shutdown never waits for it, and replies spanning a mute are discarded. */
static void tx_ready(GstPromise *promise, gpointer done) {
    (void)promise;
    g_atomic_int_set((gint *)done, 1);
}

static void tx_poll(struct media *m) {
    struct tx_stats *t = &m->tx;
    if (t->pending) {
        if (!g_atomic_int_get(t->done)) return;
        if (!t->discard && reply_ok(t->pending)) {
            const GstStructure *stats = gst_promise_get_reply(t->pending);
            GstStructure *pay = NULL;
            guint ssrc, seq;
            g_object_get(m->pay, "stats", &pay, NULL);
            if (stats && pay && gst_structure_get_uint(pay, "ssrc", &ssrc) && gst_structure_get_uint(pay, "seqnum", &seq)) {
                for (gint i = 0; i < gst_structure_n_fields(stats); ++i) {
                    const GValue *v = gst_structure_get_value(stats, gst_structure_nth_field_name(stats, i));
                    if (!GST_VALUE_HOLDS_STRUCTURE(v)) continue;
                    const GstStructure *row = gst_value_get_structure(v);
                    guint source;
                    if (gst_structure_has_name(row, "outbound-rtp") &&
                        gst_structure_get_uint(row, "ssrc", &source) && source == ssrc) {
                        tx_update(t, ssrc, seq, row);
                        break;
                    }
                }
            }
            if (pay) gst_structure_free(pay);
        }
        gst_promise_unref(t->pending);
        t->pending = NULL;
    }
    if (!m->capture || g_get_monotonic_time() < t->next) return;
    t->next = g_get_monotonic_time() + G_TIME_SPAN_SECOND;
    t->discard = FALSE;
    t->done = g_new0(gint, 1);
    t->pending = gst_promise_new_with_change_func(tx_ready, t->done, g_free);
    g_signal_emit_by_name(m->rtc, "get-stats", NULL, t->pending);
}

static gboolean pump(struct media *m) {
    // A synchronous sink failure can leave both a posted error and abort set.
    if (m->bus && !pump_errors(m)) return FALSE;
    if (g_atomic_int_get(&m->abort)) return FALSE;
    if (m->tx_enabled && m->rtc) tx_poll(m);
    if (m->bus) {
        GstWebRTCPeerConnectionState transport;
        GstWebRTCDataChannelState channel;
        g_object_get(m->rtc, "connection-state", &transport, NULL);
        g_object_get(m->channel, "ready-state", &channel, NULL);
        if (transport == GST_WEBRTC_PEER_CONNECTION_STATE_FAILED || transport == GST_WEBRTC_PEER_CONNECTION_STATE_CLOSED ||
            transport == GST_WEBRTC_PEER_CONNECTION_STATE_DISCONNECTED) return FALSE;
        if (!m->ready && transport == GST_WEBRTC_PEER_CONNECTION_STATE_CONNECTED && channel == GST_WEBRTC_DATA_CHANNEL_STATE_OPEN) {
            if (!send_relay(m, "{\"type\":\"SessionConfiguration\",\"channelVersion\":1,\"contentMessage\":\"{\\\"messageVersion\\\":1,\\\"useSessionDocumentForPrivacy\\\":false}\"}") ||
                !emit(event("transport-ready"))) return FALSE;
            m->ready = TRUE;
        }
    }
    for (guint i = 0; i < 32; ++i) {
        JsonObject *o = g_async_queue_try_pop(m->events);
        if (!o) break;
        if (!emit(o)) return FALSE;
    }
    reap_tracks(m, FALSE);
    return report_activity(m);
}

static gboolean run(struct media *m) {
    JsonObject *o = event("ready");
    json_object_set_int_member(o, "version", 1);
    if (!emit(o)) return FALSE;
    GString *frame = g_string_new(NULL);
    gboolean ok = TRUE;
    while (m->running && ok) {
        if (!pump(m)) { ok = FALSE; break; }
        struct pollfd fd = { .fd = STDIN_FILENO, .events = POLLIN };
        int ready = poll(&fd, 1, 25);
        if (ready < 0 && errno != EINTR) { ok = FALSE; break; }
        if (ready <= 0) continue;
        gchar chunk[8192];
        ssize_t n = read(STDIN_FILENO, chunk, sizeof(chunk));
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) continue;
        if (n <= 0) { ok = n == 0 && !frame->len; break; }
        if (memchr(chunk, '\0', (gsize)n)) { ok = FALSE; break; }
        const gchar *start = chunk, *end = chunk + n;
        while (start < end && ok && m->running) {
            const gchar *nl = memchr(start, '\n', (gsize)(end - start));
            const gchar *stop = nl ? nl : end;
            if (frame->len + (gsize)(stop - start) >= MAX_FRAME) { ok = FALSE; break; }
            g_string_append_len(frame, start, stop - start);
            if (nl) {
                ok = command(m, frame->str, frame->len);
                g_string_truncate(frame, 0);
            }
            start = nl ? nl + 1 : end;
        }
    }
    g_string_free(frame, TRUE);
    return ok;
}

static void cleanup(struct media *m) {
    g_atomic_int_set(&m->closing, 1);
    mute(m);
    if (m->tx.pending) gst_promise_unref(m->tx.pending);
    if (m->channel) gst_webrtc_data_channel_close(m->channel);
    if (m->pipeline) gst_element_set_state(m->pipeline, GST_STATE_NULL);
    reap_tracks(m, TRUE);
    if (m->channel) g_object_unref(m->channel);
    if (m->bus && m->send_level) gst_bus_set_sync_handler(m->bus, NULL, NULL, NULL);
    if (m->send_level) gst_object_unref(m->send_level);
    if (m->bus) gst_object_unref(m->bus);
    if (m->send_mid) gst_object_unref(m->send_mid);
    if (m->pay) gst_object_unref(m->pay);
    if (m->rtp_gate) gst_object_unref(m->rtp_gate);
    if (m->silence) gst_object_unref(m->silence);
    if (m->selector) gst_object_unref(m->selector);
    if (m->rtc) gst_object_unref(m->rtc);
    if (m->pipeline) gst_object_unref(m->pipeline);
    g_ptr_array_unref(m->tracks);
    g_mutex_clear(&m->tracks_lock);
    g_async_queue_unref(m->events);
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--inputs") && !isatty(STDOUT_FILENO)) {
        if (!gst_init_check(NULL, NULL, NULL)) return 1;
        JsonArray *rows = inputs();
        if (!rows) return 1;
        JsonObject *result = event("inputs");
        json_object_set_array_member(result, "rows", rows);
        return emit(result) ? 0 : 1;
    }
    gboolean tx = argc == 2 && !strcmp(argv[1], "--tx-summary");
    if ((argc != 1 && !tx) || isatty(STDIN_FILENO) || isatty(STDOUT_FILENO) || !gst_init_check(NULL, NULL, NULL) ||
        fcntl(STDIN_FILENO, F_SETFL, O_NONBLOCK) < 0 || fcntl(STDOUT_FILENO, F_SETFL, O_NONBLOCK) < 0) return 1;
    const gchar *plugins[] = {"webrtcbin", "nicesrc", "opusenc", "opusdec", "valve", "input-selector",
#ifndef NEXUS_MEDIA_TEST
        "pulsesink", "pulsesrc",
#endif
    };
    for (guint i = 0; i < G_N_ELEMENTS(plugins); ++i) {
        GstElementFactory *factory = gst_element_factory_find(plugins[i]);
        if (!factory) return 1;
        gst_object_unref(factory);
    }
    struct media m = {.events = g_async_queue_new_full((GDestroyNotify)json_object_unref),
        .tracks = g_ptr_array_new(), .running = TRUE, .tx_enabled = tx};
    g_mutex_init(&m.tracks_lock);
    gboolean ok = run(&m);
    cleanup(&m);
    tx_summary(&m);
    if (!ok) (void)emit(failure_event(&m));
    return ok ? 0 : 1;
}
