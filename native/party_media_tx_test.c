/* Inert only: test sine or silence, fakesink, no RTC or PulseAudio. */
#define NEXUS_MEDIA_TEST
#define main fixture_entry
#include "party_media.c"
#undef main
#include <assert.h>
#include <stdio.h>

static void configure(GstBin *bin, GstElement *added, gpointer user) {
    (void)bin;
    if (!GST_IS_BIN(added)) return;
    GstElement *src = gst_bin_get_by_name(GST_BIN(added), "nexus-mic-source");
    assert(src);
    if (user) g_object_set(src, "volume", 0., NULL);
    gst_object_unref(src);
}

static void check(int fd, const char *name, gboolean enabled, gboolean on, gboolean silent,
                  gboolean closed, gboolean play, guint expected) {
    struct media m = { .active = TRUE, .can_send = TRUE, .tx_enabled = enabled, .tx_direction = 3 };
    GError *error = NULL;
    m.pipeline = gst_parse_launch("input-selector name=send sync-streams=true drop-backwards=true ! queue ! opusenc name=party_encoder ! "
        "rtpopuspay name=party_pay auto-header-extension=false pt=111 ! capsfilter name=outcaps caps=" OPUS_CAPS ",a-mid=(string)15 ! "
        "valve name=rtp_gate drop=true drop-mode=forward-sticky-events ! fakesink async=false sync=false "
        "audiotestsrc is-live=true wave=silence ! " AUDIO_CAPS " ! send.", &error);
    g_assert_no_error(error);
    m.selector = gst_bin_get_by_name(GST_BIN(m.pipeline), "send");
    m.silence = gst_element_get_static_pad(m.selector, "sink_0");
    m.rtp_gate = gst_bin_get_by_name(GST_BIN(m.pipeline), "rtp_gate");
    tx_attach(&m);
    g_object_set(m.selector, "active-pad", m.silence, NULL);
    g_object_set(m.rtp_gate, "drop", closed, NULL);
    g_signal_connect(m.pipeline, "element-added", G_CALLBACK(configure), GINT_TO_POINTER(silent));
    if (play) assert(gst_element_set_state(m.pipeline, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE);
    if (on) assert(microphone(&m, TRUE) && m.capture);
    if (play) {
        gint64 deadline = g_get_monotonic_time() + 2 * G_TIME_SPAN_SECOND;
        while (enabled && on && g_get_monotonic_time() < deadline &&
               (!g_atomic_int_get(&m.tx_samples) || (!closed && g_atomic_int_get(&m.tx_packets) < 8)))
            g_usleep(5000);
        g_usleep(100000);
    }
    if (on) assert(microphone(&m, FALSE) && !m.capture);
    gint packets = g_atomic_int_get(&m.tx_packets);
    if (play) g_usleep(150000);
    assert(g_atomic_int_get(&m.tx_packets) == packets);
    gst_element_set_state(m.pipeline, GST_STATE_NULL);
    tx_summary(&m);
    guint8 data[24];
    ssize_t n = recv(fd, data, sizeof(data), MSG_DONTWAIT);
    if (enabled) {
        assert(n == 23 && data[0] == expected && data[5] == 3 && !data[6]);
        guint32 active, observed;
        memcpy(&active, data + 7, sizeof(active));
        memcpy(&observed, data + 11, sizeof(observed));
        assert(GUINT32_FROM_LE(active) <= GUINT32_FROM_LE(observed));
        assert((observed != 0) == (on && play));
        assert((active != 0) == (on && play && !silent));
        guint32 count;
        memcpy(&count, data + 1, sizeof(count));
        assert(GUINT32_FROM_LE(count) == (guint32)packets);
        assert((packets > 0) == (on && play && !closed));
    } else {
        assert(n == -1 && errno == EAGAIN && !m.tx_selected && !m.tx_samples && !packets);
        assert(!m.tx_observed && !m.tx_active && !m.tx.pending);
    }
    fprintf(stderr, "%s summary=%s rtp=%d unchanged-after-mute=yes\n", name,
            enabled ? (const char *[]){"off","unobserved","below-threshold","signal"}[expected] : "disabled", packets);
    gst_object_unref(m.silence); gst_object_unref(m.selector);
    gst_object_unref(m.rtp_gate); gst_object_unref(m.pipeline);
}

static void report(struct tx_stats *t, guint sender, guint seq, guint packets, guint about, guint highest) {
    GstStructure *source = gst_structure_new("source", "have-rb", G_TYPE_BOOLEAN, TRUE,
        "rb-ssrc", G_TYPE_UINT, about, "rb-exthighestseq", G_TYPE_UINT, highest, NULL);
    GstStructure *row = gst_structure_new("outbound-rtp", "packets-sent", G_TYPE_UINT64, (guint64)packets,
        "bytes-sent", G_TYPE_UINT64, (guint64)packets * 3, "gst-rtpsource-stats", GST_TYPE_STRUCTURE, source, NULL);
    tx_update(t, sender, seq, row);
    gst_structure_free(row);
    gst_structure_free(source);
}

static void windows(void) {
    struct tx_stats t = {0};
    report(&t, 7, 65530, 80, 7, 65529);
    report(&t, 7, 4, 90, 8, 65538);
    assert(!t.have_report && t.sampled && t.packet_delta == 10 && t.byte_delta == 30);
    report(&t, 7, 14, 100, 7, 65540);
    report(&t, 7, 24, 110, 7, 65540);
    assert(t.have_report && !t.advanced);
    report(&t, 8, 400, 2, 8, 400);
    assert(!t.have_report && t.packet_delta == 30);
    report(&t, 8, 420, 22, 8, 410);
    report(&t, 8, 430, 32, 8, 425);
    assert(t.advanced && t.packet_delta == 60 && t.byte_delta == 180);
    fputs("Stats: stale, mismatched and repeated reports ignored; only matching progress counted\n", stderr);
}

static void profile(const gchar *attributes, gboolean level, gboolean fec) {
    GString *text = g_string_new("v=0\r\n");
    for (guint i = 0; i < RECV_SLOTS; ++i)
        g_string_append_printf(text, "m=audio 9 RTP/AVP 111\r\na=mid:%u\r\na=sendonly\r\n"
            "a=extmap:2 " RTP_LEVEL_URI "\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 useinbandfec=1\r\n", i);
    g_string_append_printf(text, "m=audio 9 RTP/AVP 111\r\na=mid:15\r\na=rtpmap:111 opus/48000/2\r\n"
        "a=extmap:1 " RTP_MID_URI "\r\n%sm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:16\r\n", attributes);
    GstSDPMessage *msg = NULL;
    assert(gst_sdp_message_new_from_text(text->str, &msg) == GST_SDP_OK && valid_answer(msg));
    assert(send_extension_negotiated(msg, "2", RTP_LEVEL_URI, "vad=on") == level);
    assert(receiver_accepts_fec(msg) == fec);
    assert(send_mid_negotiated(msg) == !strstr(attributes, "a=inactive"));
    gst_sdp_message_free(msg);
    g_string_free(text, TRUE);
}

int main(void) {
    gst_init(NULL, NULL);
    profile("a=recvonly\r\na=extmap:2 " RTP_LEVEL_URI "\r\na=fmtp:111 minptime=10;useinbandfec=1\r\n", TRUE, TRUE);
    profile("a=extmap:2/recvonly " RTP_LEVEL_URI " vad=on\r\na=fmtp:111 useinbandfec=0\r\n", TRUE, FALSE);
    profile("a=extmap:2 " RTP_LEVEL_URI " vad=off\r\na=fmtp:111 useinbandfec=1\r\n", FALSE, TRUE);
    profile("a=extmap:2/sendonly " RTP_LEVEL_URI "\r\na=fmtp:110 useinbandfec=1\r\n", FALSE, FALSE);
    profile("a=inactive\r\na=extmap:2 " RTP_LEVEL_URI "\r\na=fmtp:111 useinbandfec=1\r\n", FALSE, FALSE);
    profile("a=extmap:2 " RTP_LEVEL_URI "\r\na=extmap:2 other\r\na=fmtp:111 useinbandfec=1;useinbandfec=0\r\n", FALSE, FALSE);
    profile("a=extmap:2 " RTP_LEVEL_URI "\r\na=extmap:4 " RTP_LEVEL_URI "\r\n", FALSE, FALSE);
    profile("", FALSE, FALSE);
    fputs("Voice profile: accepted, declined, conflicting, wrong direction and unrelated slots OK\n", stderr);
    windows();
    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    assert(fd >= 0 && g_getenv("HOME"));
    assert(g_snprintf(address.sun_path, sizeof(address.sun_path), "%s/tx.sock", g_getenv("HOME")) < (int)sizeof(address.sun_path));
    assert(bind(fd, (struct sockaddr *)&address, sizeof(address)) == 0);
    check(fd, "disabled", FALSE, TRUE, FALSE, FALSE, TRUE, 0);
    check(fd, "muted", TRUE, FALSE, FALSE, FALSE, TRUE, 0);
    check(fd, "no buffers", TRUE, TRUE, FALSE, FALSE, FALSE, 1);
    check(fd, "silent", TRUE, TRUE, TRUE, FALSE, TRUE, 2);
    check(fd, "signal", TRUE, TRUE, FALSE, FALSE, TRUE, 3);
    check(fd, "closed", TRUE, TRUE, FALSE, TRUE, TRUE, 3);
    close(fd);
    return 0;
}
