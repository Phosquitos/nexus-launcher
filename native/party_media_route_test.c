/* Exercise the actual helper's SDP parser and answer() before any transport. */
#define NEXUS_MEDIA_TEST
#define main nexus_media_entry_for_fixture
#include "party_media.c"
#undef main
#include <assert.h>
#include <stdio.h>

struct observations { guint descriptions, adds, indices[4]; gboolean fail_description; };

static void observe_description(GstElement *rtc, GstWebRTCSessionDescription *desc,
                                GstPromise *promise, struct observations *seen) {
    assert(desc && desc->type == GST_WEBRTC_SDP_TYPE_ANSWER);
    ++seen->descriptions;
    g_signal_stop_emission_by_name(rtc, "set-remote-description");
    gst_promise_reply(promise, seen->fail_description ? gst_structure_new("fixture", "error", G_TYPE_BOOLEAN, TRUE, NULL) : NULL);
}

static void observe_candidate(GstElement *rtc, guint index, const gchar *candidate,
                              struct observations *seen) {
    assert(seen->descriptions == 1 && seen->adds < G_N_ELEMENTS(seen->indices));
    assert(!g_strcmp0(candidate, "candidate:synthetic"));
    seen->indices[seen->adds++] = index;
    g_signal_stop_emission_by_name(rtc, "add-ice-candidate");
}

static char *fixture_sdp(const char *scenario) {
    GString *sdp = g_string_new("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n");
    for (guint n = 0; n < RECV_SLOTS + 2; ++n) {
        const char *line = n == RECV_SLOTS + 1 ? "application 9 UDP/DTLS/SCTP webrtc-datachannel" : "audio 9 UDP/TLS/RTP/SAVPF 111";
        g_string_append_printf(sdp, "m=%s\r\nc=IN IP4 127.0.0.1\r\n", line);
        if (n != 2 || strcmp(scenario, "missing-section-mid"))
            g_string_append_printf(sdp, "a=mid:fixture-%u\r\n", n);
        if (n == 3 && !strcmp(scenario, "across")) g_string_append(sdp, "a=mid:fixture-2\r\n");
        if (n == 2 && !strcmp(scenario, "duplicate")) g_string_append(sdp, "a=mid:fixture-2\r\n");
        if (n == 2 && !strcmp(scenario, "ambiguous")) g_string_append(sdp, "a=mid:other\r\n");
    }
    return g_string_free(sdp, FALSE);
}

static JsonObject *row(gint index, const char *mid, gboolean normalized) {
    JsonObject *row = json_object_new();
    json_object_set_string_member(row, "candidate", "candidate:synthetic");
    if (index >= 0) json_object_set_int_member(row, "sdpMLineIndex", index);
    if (mid) json_object_set_string_member(row, "sdpMid", mid);
    if (normalized) json_object_set_boolean_member(row, "normalizedMLineIndex", TRUE);
    return row;
}

static void verify_failure_event(struct media *m, const char *event_kind, const char *answer_kind) {
    JsonObject *frame = failure_event(m);
    assert(!g_strcmp0(text(frame, "event", 32), event_kind));
    assert(!g_strcmp0(text(frame, "kind", 32), answer_kind));
    assert(json_object_get_size(frame) == (answer_kind ? 2u : 1u));
    json_object_unref(frame);
}

static void verify(const char *scenario, JsonArray *rows, enum answer_failure expected) {
    struct media m = { .rtc = gst_element_factory_make("webrtcbin", NULL) };
    assert(m.rtc);
    struct observations seen = { .fail_description = expected == ANSWER_FAILURE_DESCRIPTION };
    g_signal_connect(m.rtc, "set-remote-description", G_CALLBACK(observe_description), &seen);
    g_signal_connect(m.rtc, "add-ice-candidate", G_CALLBACK(observe_candidate), &seen);
    JsonObject *obj = json_object_new();
    g_autofree char *sdp = fixture_sdp(scenario);
    json_object_set_string_member(obj, "sdp", sdp);
    json_object_set_array_member(obj, "candidates", rows);
    const gboolean fail_ack = !strcmp(scenario, "ack-write");
    int saved = -1;
    if (fail_ack) {
        int full = open("/dev/full", O_WRONLY);
        saved = dup(STDOUT_FILENO);
        assert(full >= 0 && saved >= 0 && dup2(full, STDOUT_FILENO) >= 0);
        close(full);
    }
    gboolean accepted = answer(&m, obj);
    if (fail_ack) {
        assert(dup2(saved, STDOUT_FILENO) >= 0);
        close(saved);
    }
    assert(accepted == (expected == ANSWER_FAILURE_NONE && !fail_ack));
    assert(m.answered == (expected == ANSWER_FAILURE_NONE));
    assert(m.answer_failure == expected);
    assert(seen.descriptions == (expected == ANSWER_FAILURE_NONE || expected == ANSWER_FAILURE_DESCRIPTION ? 1u : 0u));
    assert(seen.adds == (expected == ANSWER_FAILURE_NONE ? 3u : 0u));
    if (expected == ANSWER_FAILURE_NONE) {
        assert(seen.indices[0] == 0 && seen.indices[1] == 2 && seen.indices[2] == 3);
        if (fail_ack) verify_failure_event(&m, "failed", NULL);
    } else {
        verify_failure_event(&m, "failed-answer", expected == ANSWER_FAILURE_SHAPE ? "shape" :
            expected == ANSWER_FAILURE_ROUTE ? "route" : "description");
        m.playback_failed = TRUE;
        verify_failure_event(&m, "playback-unavailable", NULL);
    }
    json_object_unref(obj);
    gst_object_unref(m.rtc);
}

/* Use the real local pipeline, without a remote peer or audio devices. */
static void verify_audio_mids(void) {
    struct media m = { .events = g_async_queue_new_full((GDestroyNotify)json_object_unref),
        .tracks = g_ptr_array_new(), .running = TRUE };
    g_mutex_init(&m.tracks_lock);
    int saved = dup(STDOUT_FILENO), sink = open("/dev/null", O_WRONLY);
    assert(saved >= 0 && sink >= 0 && dup2(sink, STDOUT_FILENO) >= 0);
    close(sink);
    assert(start(&m));
    assert(dup2(saved, STDOUT_FILENO) >= 0);
    close(saved);
    GstWebRTCSessionDescription *local = NULL;
    g_object_get(m.rtc, "local-description", &local, NULL);
    assert(local && local->type == GST_WEBRTC_SDP_TYPE_OFFER && valid_answer(local->sdp));
    g_autoptr(GString) bundle = g_string_new("BUNDLE");
    for (guint n = 0; n < RECV_SLOTS + 1; ++n) {
        g_autofree gchar *mid = g_strdup_printf("%u", n);
        assert(unique_answer_mid(local->sdp, n, mid));
        g_string_append_printf(bundle, " %s", mid);
    }
    const GstSDPMedia *data = gst_sdp_message_get_media(local->sdp, RECV_SLOTS + 1);
    g_string_append_printf(bundle, " %s", gst_sdp_media_get_attribute_val(data, "mid"));
    assert(!g_strcmp0(gst_sdp_message_get_attribute_val(local->sdp, "group"), bundle->str));
    gst_webrtc_session_description_free(local);
    cleanup(&m);
}

int main(void) {
    assert(gst_init_check(NULL, NULL, NULL));
    verify_audio_mids();
    JsonArray *valid = json_array_new();
    json_array_add_object_element(valid, row(0, NULL, FALSE));
    json_array_add_object_element(valid, row(2, "fixture-2", TRUE));
    JsonObject *end = json_object_new();
    json_object_set_string_member(end, "candidate", "a=end-of-candidates");
    json_array_add_object_element(valid, end);
    json_array_add_object_element(valid, row(-1, "fixture-3", FALSE));
    verify("valid", json_array_ref(valid), ANSWER_FAILURE_NONE);
    verify("failed-description", json_array_ref(valid), ANSWER_FAILURE_DESCRIPTION);
    verify("ack-write", valid, ANSWER_FAILURE_NONE);

    const char *reject[] = { "conflict", "missing-selector", "missing-index", "missing-target",
        "across", "duplicate", "ambiguous", "missing-section-mid" };
    for (guint i = 0; i < G_N_ELEMENTS(reject); ++i) {
        JsonArray *rows = json_array_new();
        json_array_add_object_element(rows, row(0, NULL, FALSE));
        const char *mid = i == 1 ? NULL : i == 3 ? "fixture-missing" : "fixture-2";
        gint idx = i == 0 || i == 7 ? 1 : i == 2 ? -1 : 2;
        json_array_add_object_element(rows, row(idx, mid, TRUE));
        verify(reject[i], rows, i == 7 ? ANSWER_FAILURE_SHAPE : ANSWER_FAILURE_ROUTE);
    }
    struct media command_media = { .rtc = gst_element_factory_make("webrtcbin", NULL) };
    const char command_frame[] = "{\"command\":\"answer\"}";
    assert(command_media.rtc && !command(&command_media, command_frame, strlen(command_frame)));
    verify_failure_event(&command_media, "failed-answer", "shape");
    gst_object_unref(command_media.rtc);

    struct media gate_media = { .ready = TRUE, .active = TRUE, .tracks = g_ptr_array_new() };
    GstElement *privacy_gate = gst_element_factory_make("valve", NULL);
    GstElement *output_gate = gst_element_factory_make("valve", NULL);
    assert(privacy_gate && output_gate);
    g_object_set(privacy_gate, "drop", TRUE, NULL);
    g_object_set(output_gate, "drop", FALSE, NULL);
    struct track *gate_track = g_new0(struct track, 1);
    gate_track->gate = privacy_gate;
    gate_track->output = output_gate;
    g_ptr_array_add(gate_media.tracks, gate_track);
    gboolean dropped = FALSE;
    const char output_off[] = "{\"command\":\"output\",\"on\":false}";
    assert(command(&gate_media, output_off, strlen(output_off)));
    g_object_get(output_gate, "drop", &dropped, NULL);
    assert(dropped);
    g_object_get(privacy_gate, "drop", &dropped, NULL);
    assert(dropped);
    const char output_on[] = "{\"command\":\"output\",\"on\":true}";
    assert(command(&gate_media, output_on, strlen(output_on)));
    g_object_get(output_gate, "drop", &dropped, NULL);
    assert(!dropped);
    g_object_get(privacy_gate, "drop", &dropped, NULL);
    assert(dropped);
    assert(!gate_media.output_muted);
    const char output_bad[] = "{\"command\":\"output\",\"on\":1}";
    assert(!command(&gate_media, output_bad, strlen(output_bad)));
    gate_media.active = FALSE;
    assert(command(&gate_media, output_off, strlen(output_off)));
    g_object_get(output_gate, "drop", &dropped, NULL);
    assert(!dropped);
    g_ptr_array_free(gate_media.tracks, TRUE);
    gst_object_unref(privacy_gate);
    gst_object_unref(output_gate);
    fputs("[party-route-fixture] ordered dispatch, shape/route before any action, failed description, legacy ack-write failure, and a local output gate separate from per-peer privacy\n", stderr);
    return 0;
}
