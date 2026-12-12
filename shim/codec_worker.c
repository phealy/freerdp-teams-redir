#define _GNU_SOURCE
#include "../vendor/webrtc-sys/src/codec_worker_protocol.h"

#include <errno.h>
#include <limits.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>

struct codec {
  AVCodecContext *context;
  AVBufferRef *device;
  AVFrame *frame;
  AVFrame *transfer;
  AVPacket *packet;
  enum AVPixelFormat hardware_format;
  int encoding;
};

static int exchange(int fd, void *data, size_t size, int sending) {
  uint8_t *buffer = data;
  while (size) {
    ssize_t n = sending ? send(fd, buffer, size, MSG_NOSIGNAL)
                        : recv(fd, buffer, size, 0);
    if (n < 0 && errno == EINTR)
      continue;
    if (n <= 0)
      return 0;
    buffer += n;
    size -= (size_t)n;
  }
  return 1;
}

static void release(struct codec *codec) {
  av_frame_free(&codec->frame);
  av_frame_free(&codec->transfer);
  av_packet_free(&codec->packet);
  avcodec_free_context(&codec->context);
  av_buffer_unref(&codec->device);
}

static enum AVPixelFormat select_format(AVCodecContext *context,
                                        const enum AVPixelFormat *formats) {
  const struct codec *codec = context->opaque;
  for (; *formats != AV_PIX_FMT_NONE; ++formats)
    if (*formats == codec->hardware_format)
      return *formats;
  return AV_PIX_FMT_NONE;
}

static int configure(struct codec *codec,
                     const struct tr_codec_request *request) {
  release(codec);
  codec->encoding = request->operation == TR_CODEC_ENCODE_INIT;
  const AVCodec *implementation = NULL;
  enum AVHWDeviceType device_type = AV_HWDEVICE_TYPE_NONE;
  if (request->backend == TR_CODEC_VAAPI) {
    implementation = codec->encoding
                         ? avcodec_find_encoder_by_name("h264_vaapi")
                         : avcodec_find_decoder(AV_CODEC_ID_H264);
    device_type = AV_HWDEVICE_TYPE_VAAPI;
    codec->hardware_format = AV_PIX_FMT_VAAPI;
  } else if (request->backend == TR_CODEC_NVIDIA) {
    implementation = codec->encoding
                         ? avcodec_find_encoder_by_name("h264_nvenc")
                         : avcodec_find_decoder(AV_CODEC_ID_H264);
    device_type = AV_HWDEVICE_TYPE_CUDA;
    codec->hardware_format = AV_PIX_FMT_CUDA;
  } else if (request->backend == TR_CODEC_AMF && codec->encoding) {
    implementation = avcodec_find_encoder_by_name("h264_amf");
    codec->hardware_format = AV_PIX_FMT_NONE;
  }
  if (!implementation)
    return 0;
  if (!codec->encoding) {
    int supported = 0;
    for (int i = 0;; ++i) {
      const AVCodecHWConfig *config = avcodec_get_hw_config(implementation, i);
      if (!config)
        break;
      if (config->device_type == device_type &&
          config->pix_fmt == codec->hardware_format &&
          (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX))
        supported = 1;
    }
    if (!supported)
      return 0;
  }
  if (device_type != AV_HWDEVICE_TYPE_NONE &&
      av_hwdevice_ctx_create(&codec->device, device_type, NULL, NULL, 0) < 0)
    return 0;
  codec->context = avcodec_alloc_context3(implementation);
  codec->frame = av_frame_alloc();
  codec->transfer = av_frame_alloc();
  codec->packet = av_packet_alloc();
  if (!codec->context || !codec->frame || !codec->transfer || !codec->packet)
    return 0;
  AVCodecContext *context = codec->context;
  context->opaque = codec;
  context->thread_count = 1;
  context->flags |= AV_CODEC_FLAG_LOW_DELAY;
  context->time_base = (AVRational){1, 90000};
  context->pkt_timebase = context->time_base;
  if (codec->device) {
    context->hw_device_ctx = av_buffer_ref(codec->device);
    if (!context->hw_device_ctx)
      return 0;
  }
  if (!codec->encoding) {
    context->get_format = select_format;
    context->hwaccel_flags |= AV_HWACCEL_FLAG_ALLOW_PROFILE_MISMATCH;
    return avcodec_open2(context, implementation, NULL) >= 0;
  }
  if (!tr_codec_i420_size(request->width, request->height) ||
      !request->bitrate || !request->framerate || request->framerate > 240)
    return 0;
  context->width = (int)request->width;
  context->height = (int)request->height;
  context->bit_rate = request->bitrate;
  context->rc_max_rate = request->bitrate;
  context->rc_buffer_size =
      (int)(request->bitrate > INT_MAX ? INT_MAX : request->bitrate);
  context->framerate = (AVRational){(int)request->framerate, 1};
  context->time_base = (AVRational){1, (int)request->framerate};
  context->pkt_timebase = context->time_base;
  context->gop_size = (int)request->framerate * 2;
  context->max_b_frames = 0;
  context->profile = AV_PROFILE_H264_CONSTRAINED_BASELINE;
  context->pix_fmt =
      request->backend == TR_CODEC_VAAPI ? AV_PIX_FMT_VAAPI : AV_PIX_FMT_NV12;
  av_opt_set(context->priv_data, "aud", "1", 0);
  av_opt_set(context->priv_data, "bf", "0", 0);
  if (request->backend == TR_CODEC_NVIDIA) {
    av_opt_set(context->priv_data, "preset", "p1", 0);
    av_opt_set(context->priv_data, "tune", "ull", 0);
    av_opt_set(context->priv_data, "zerolatency", "1", 0);
    av_opt_set(context->priv_data, "rc-lookahead", "0", 0);
    av_opt_set(context->priv_data, "forced-idr", "1", 0);
    av_opt_set(context->priv_data, "profile", "baseline", 0);
  } else if (request->backend == TR_CODEC_AMF) {
    av_opt_set(context->priv_data, "usage", "ultralowlatency", 0);
    av_opt_set(context->priv_data, "profile", "baseline", 0);
  }
  if (request->backend == TR_CODEC_VAAPI) {
    context->hw_frames_ctx = av_hwframe_ctx_alloc(codec->device);
    if (!context->hw_frames_ctx)
      return 0;
    AVHWFramesContext *frames =
        (AVHWFramesContext *)context->hw_frames_ctx->data;
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = context->width;
    frames->height = context->height;
    frames->initial_pool_size = 8;
    if (av_hwframe_ctx_init(context->hw_frames_ctx) < 0)
      return 0;
    av_opt_set(context->priv_data, "async_depth", "1", 0);
    av_opt_set(context->priv_data, "rc_mode", "CBR", 0);
  }
  return avcodec_open2(context, implementation, NULL) >= 0;
}

static int encode_input(struct codec *codec,
                        const struct tr_codec_request *request,
                        const uint8_t *memory) {
  AVCodecContext *context = codec->context;
  if (request->width != (uint32_t)context->width ||
      request->height != (uint32_t)context->height ||
      request->size != tr_codec_i420_size(request->width, request->height))
    return 0;
  AVFrame *frame = codec->transfer;
  av_frame_unref(frame);
  frame->format = AV_PIX_FMT_NV12;
  frame->width = context->width;
  frame->height = context->height;
  if (av_frame_get_buffer(frame, 32) < 0)
    return 0;
  const size_t ysize = (size_t)request->width * request->height;
  const uint32_t chroma_width = (request->width + 1) / 2;
  const uint32_t chroma_height = (request->height + 1) / 2;
  for (uint32_t y = 0; y < request->height; ++y)
    memcpy(frame->data[0] + y * frame->linesize[0], memory + y * request->width,
           request->width);
  for (uint32_t y = 0; y < chroma_height; ++y)
    for (uint32_t x = 0; x < chroma_width; ++x) {
      frame->data[1][y * frame->linesize[1] + x * 2] =
          memory[ysize + y * chroma_width + x];
      frame->data[1][y * frame->linesize[1] + x * 2 + 1] =
          memory[ysize + (size_t)chroma_width * chroma_height +
                 y * chroma_width + x];
    }
  if (context->pix_fmt == AV_PIX_FMT_VAAPI) {
    av_frame_unref(codec->frame);
    if (av_hwframe_get_buffer(context->hw_frames_ctx, codec->frame, 0) < 0 ||
        av_hwframe_transfer_data(codec->frame, frame, 0) < 0)
      return 0;
    frame = codec->frame;
  }
  frame->pts = request->timestamp;
  frame->pict_type =
      request->keyframe ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
  const int result = avcodec_send_frame(context, frame);
  av_frame_unref(codec->frame);
  av_frame_unref(codec->transfer);
  return result >= 0;
}

static int process(struct codec *codec, const struct tr_codec_request *request,
                   struct tr_codec_reply *reply, uint8_t *memory) {
  if (!codec->context || !request->size || request->size > TR_CODEC_CAPACITY)
    return 0;
  if (request->operation == TR_CODEC_ENCODE && codec->encoding) {
    if (!encode_input(codec, request, memory))
      return 0;
  } else if (request->operation == TR_CODEC_DECODE && !codec->encoding) {
    if (av_new_packet(codec->packet, (int)request->size) < 0)
      return 0;
    memcpy(codec->packet->data, memory, request->size);
    codec->packet->pts = codec->packet->dts = request->timestamp;
    const int result = avcodec_send_packet(codec->context, codec->packet);
    av_packet_unref(codec->packet);
    if (result < 0)
      return 0;
  } else {
    return 0;
  }
  size_t offset = 0;
  for (;;) {
    const int result =
        codec->encoding ? avcodec_receive_packet(codec->context, codec->packet)
                        : avcodec_receive_frame(codec->context, codec->frame);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF)
      return 1;
    if (result < 0 || reply->count >= TR_CODEC_OUTPUTS)
      return 0;
    struct tr_codec_output *out = &reply->outputs[reply->count++];
    out->offset = (uint32_t)offset;
    if (codec->encoding) {
      if (codec->packet->size <= 0 ||
          (size_t)codec->packet->size > TR_CODEC_CAPACITY - offset)
        return 0;
      out->size = (uint32_t)codec->packet->size;
      out->width = (uint32_t)codec->context->width;
      out->height = (uint32_t)codec->context->height;
      out->timestamp = codec->packet->pts;
      out->keyframe = !!(codec->packet->flags & AV_PKT_FLAG_KEY);
      memcpy(memory + offset, codec->packet->data, out->size);
      av_packet_unref(codec->packet);
    } else {
      if (codec->frame->format != codec->hardware_format ||
          av_hwframe_transfer_data(codec->transfer, codec->frame, 0) < 0)
        return 0;
      AVFrame *frame = codec->transfer;
      out->width = (uint32_t)frame->width;
      out->height = (uint32_t)frame->height;
      const size_t size = tr_codec_i420_size(out->width, out->height);
      if (!size || size > TR_CODEC_CAPACITY - offset)
        return 0;
      out->size = (uint32_t)size;
      out->timestamp = codec->frame->pts;
      out->primaries = codec->frame->color_primaries;
      out->transfer = codec->frame->color_trc;
      out->matrix = codec->frame->colorspace;
      out->range = codec->frame->color_range;
      uint8_t *destination = memory + offset;
      const size_t ysize = (size_t)out->width * out->height;
      const uint32_t cw = (out->width + 1) / 2;
      const uint32_t ch = (out->height + 1) / 2;
      for (uint32_t y = 0; y < out->height; ++y)
        memcpy(destination + y * out->width,
               frame->data[0] + y * frame->linesize[0], out->width);
      if (frame->format == AV_PIX_FMT_NV12) {
        for (uint32_t y = 0; y < ch; ++y)
          for (uint32_t x = 0; x < cw; ++x) {
            destination[ysize + y * cw + x] =
                frame->data[1][y * frame->linesize[1] + x * 2];
            destination[ysize + (size_t)cw * ch + y * cw + x] =
                frame->data[1][y * frame->linesize[1] + x * 2 + 1];
          }
      } else if (frame->format == AV_PIX_FMT_YUV420P ||
                 frame->format == AV_PIX_FMT_YUVJ420P) {
        for (uint32_t y = 0; y < ch; ++y) {
          memcpy(destination + ysize + y * cw,
                 frame->data[1] + y * frame->linesize[1], cw);
          memcpy(destination + ysize + (size_t)cw * ch + y * cw,
                 frame->data[2] + y * frame->linesize[2], cw);
        }
      } else {
        return 0;
      }
      av_frame_unref(codec->frame);
      av_frame_unref(codec->transfer);
    }
    offset += out->size;
  }
}

int main(int argc, char **argv) {
  if (argc != 2)
    return 1;
  const pid_t parent = (pid_t)strtol(argv[1], NULL, 10);
  if (parent <= 1 || prctl(PR_SET_PDEATHSIG, SIGKILL) < 0 ||
      getppid() != parent)
    return 1;
  const struct rlimit no_core = {0, 0};
  if (setrlimit(RLIMIT_CORE, &no_core) < 0 || prctl(PR_SET_DUMPABLE, 0) < 0 ||
      prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0)
    return 1;
  av_log_set_level(AV_LOG_QUIET);
  uint8_t *memory =
      mmap(NULL, TR_CODEC_CAPACITY, PROT_READ | PROT_WRITE, MAP_SHARED, 4, 0);
  if (memory == MAP_FAILED)
    return 1;
  struct codec codec = {0};
  struct tr_codec_request request;
  while (exchange(3, &request, sizeof(request), 0)) {
    struct tr_codec_reply reply = {.magic = TR_CODEC_MAGIC};
    if (request.magic != TR_CODEC_MAGIC)
      break;
    if (request.operation == TR_CODEC_DECODE_INIT ||
        request.operation == TR_CODEC_ENCODE_INIT)
      reply.ok = configure(&codec, &request);
    else
      reply.ok = process(&codec, &request, &reply, memory);
    if (!exchange(3, &reply, sizeof(reply), 1) || !reply.ok)
      break;
  }
  release(&codec);
  munmap(memory, TR_CODEC_CAPACITY);
  close(3);
  close(4);
  return 0;
}
