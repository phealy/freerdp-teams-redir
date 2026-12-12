#pragma once

#include <freerdp/freerdp.h>
#include "tr_core.h"

typedef struct tr_video_sink tr_video_sink;

tr_video_sink* tr_video_sink_new(rdpContext* context);
void tr_video_sink_free(tr_video_sink* sink);
void tr_video_sink_control(tr_video_sink* sink, uint32_t window, const tr_video_state* state);
void tr_video_sink_frame(tr_video_sink* sink, uint32_t window, uint32_t width, uint32_t height,
                         const uint8_t* y, const uint8_t* u, const uint8_t* v);
