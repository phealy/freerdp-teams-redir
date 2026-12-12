#ifndef TEAMS_REDIR_CODEC_WORKER_PROTOCOL_H
#define TEAMS_REDIR_CODEC_WORKER_PROTOCOL_H

#include <stddef.h>
#include <stdint.h>

#define TR_CODEC_MAGIC 0x54524331U
#define TR_CODEC_CAPACITY (64U * 1024U * 1024U)
#define TR_CODEC_OUTPUTS 16U

enum tr_codec_operation {
  TR_CODEC_DECODE_INIT = 1,
  TR_CODEC_ENCODE_INIT,
  TR_CODEC_DECODE,
  TR_CODEC_ENCODE
};

enum tr_codec_backend { TR_CODEC_VAAPI = 1, TR_CODEC_NVIDIA, TR_CODEC_AMF };

struct tr_codec_request {
  uint32_t magic;
  uint32_t operation;
  uint32_t backend;
  uint32_t width;
  uint32_t height;
  uint32_t bitrate;
  uint32_t framerate;
  uint32_t keyframe;
  uint32_t size;
  int64_t timestamp;
};

struct tr_codec_output {
  uint32_t offset;
  uint32_t size;
  uint32_t width;
  uint32_t height;
  uint32_t keyframe;
  int32_t primaries;
  int32_t transfer;
  int32_t matrix;
  int32_t range;
  int64_t timestamp;
};

struct tr_codec_reply {
  uint32_t magic;
  uint32_t ok;
  uint32_t count;
  struct tr_codec_output outputs[TR_CODEC_OUTPUTS];
};

static inline size_t tr_codec_i420_size(uint32_t width, uint32_t height) {
  if (!width || !height || width > 8192 || height > 8192)
    return 0;
  const size_t size = (size_t)width * height +
                      2 * (size_t)((width + 1) / 2) * ((height + 1) / 2);
  return size <= TR_CODEC_CAPACITY ? size : 0;
}

#endif
