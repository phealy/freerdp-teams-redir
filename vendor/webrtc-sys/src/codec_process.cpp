#include "codec_process.h"

#include <dlfcn.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#include <array>
#include <cerrno>
#include <chrono>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <map>
#include <optional>
#include <string>
#include <vector>

#include "api/video/i420_buffer.h"
#include "codec_worker_protocol.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "libyuv/convert.h"
#include "libyuv/planar_functions.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"

namespace livekit_ffi {
namespace {

bool Enabled(const char* name, const char* legacy) {
  const char* value = getenv(name);
  if (!value)
    value = getenv(legacy);
  return value && std::strcmp(value, "1") == 0;
}

std::string WorkerPath() {
  Dl_info location{};
  if (!dladdr(reinterpret_cast<const void*>(&WorkerPath), &location) ||
      !location.dli_fname)
    return {};
  const std::string library(location.dli_fname);
  const auto separator = library.find_last_of('/');
  if (separator == std::string::npos)
    return {};
  return library.substr(0, separator + 1) + "teams-redir-codec";
}

// Each codec instance owns one child and its transport; no driver is loaded
// here.
class Process {
 public:
  ~Process() { Stop(); }
  Process() = default;
  Process(const Process&) = delete;
  Process& operator=(const Process&) = delete;

  bool Start(tr_codec_request request, uint32_t preferred = 0) {
    Stop();
    std::array<uint32_t, 3> backends{TR_CODEC_NVIDIA, TR_CODEC_VAAPI,
                                     TR_CODEC_AMF};
    const char* preference = getenv("LIVEKIT_PREFERRED_HW_ENCODER");
    if (preference && std::strcmp(preference, "vaapi") == 0)
      std::swap(backends[0], backends[1]);
    else if (preference && std::strcmp(preference, "amf") == 0)
      backends = {TR_CODEC_AMF, TR_CODEC_VAAPI, TR_CODEC_NVIDIA};
    for (const auto backend : backends) {
      if ((preferred && preferred != backend) ||
          (request.operation == TR_CODEC_DECODE_INIT &&
           backend == TR_CODEC_AMF))
        continue;
      request.backend = backend;
      tr_codec_reply reply{};
      if (Spawn() && Call(request, reply, 10000)) {
        backend_ = backend;
        return true;
      }
      Stop();
    }
    return false;
  }

  bool Call(tr_codec_request request,
            tr_codec_reply& reply,
            int timeout_ms = 2000) {
    if (pid_ <= 0 || request.size > TR_CODEC_CAPACITY)
      return false;
    if (!request.backend)
      request.backend = backend_;
    request.magic = TR_CODEC_MAGIC;
    const auto deadline = std::chrono::steady_clock::now() +
                          std::chrono::milliseconds(timeout_ms);
    if (!Exchange(&request, sizeof(request), true, deadline) ||
        !Exchange(&reply, sizeof(reply), false, deadline) ||
        reply.magic != TR_CODEC_MAGIC || reply.ok != 1 ||
        reply.count > TR_CODEC_OUTPUTS) {
      Stop();
      return false;
    }
    size_t end = 0;
    for (uint32_t i = 0; i < reply.count; ++i) {
      const auto& out = reply.outputs[i];
      if (out.offset != end || !out.size ||
          out.size > TR_CODEC_CAPACITY - end ||
          !tr_codec_i420_size(out.width, out.height) || out.keyframe > 1 ||
          (request.operation == TR_CODEC_DECODE &&
           out.size != tr_codec_i420_size(out.width, out.height))) {
        Stop();
        return false;
      }
      end += out.size;
    }
    return true;
  }

  void Stop() {
    if (socket_ >= 0) {
      close(socket_);
      socket_ = -1;
    }
    if (pid_ > 0) {
      for (int attempt = 0; attempt < 40; ++attempt) {
        const auto result = waitpid(pid_, nullptr, WNOHANG);
        if (result == pid_ || (result < 0 && errno == ECHILD)) {
          pid_ = -1;
          break;
        }
        usleep(5000);
      }
      if (pid_ > 0) {
        kill(pid_, SIGKILL);
        while (waitpid(pid_, nullptr, 0) < 0 && errno == EINTR) {
        }
      }
      pid_ = -1;
    }
    if (memory_) {
      munmap(memory_, TR_CODEC_CAPACITY);
      memory_ = nullptr;
    }
    backend_ = 0;
  }

  bool active() const { return pid_ > 0; }
  uint8_t* memory() { return memory_; }
  const char* name() const {
    switch (backend_) {
      case TR_CODEC_VAAPI:
        return "Isolated VA-API H264";
      case TR_CODEC_NVIDIA:
        return "Isolated NVIDIA H264";
      case TR_CODEC_AMF:
        return "Isolated AMD AMF H264";
      default:
        return "Software H264";
    }
  }

 private:
  bool Spawn() {
    const auto executable = WorkerPath();
    if (executable.empty() || executable.front() != '/' ||
        access(executable.c_str(), X_OK) < 0)
      return false;
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, pair) < 0)
      return false;
    socket_ = pair[0];
    const int child = fcntl(pair[1], F_DUPFD_CLOEXEC, 5);
    close(pair[1]);
    int mapping =
        memfd_create("teams-redir-codec", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (mapping >= 0) {
      const int duplicate = fcntl(mapping, F_DUPFD_CLOEXEC, 5);
      close(mapping);
      mapping = duplicate;
    }
    if (child < 0 || mapping < 0 || ftruncate(mapping, TR_CODEC_CAPACITY) < 0 ||
        fcntl(mapping, F_ADD_SEALS, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL) <
            0) {
      if (child >= 0)
        close(child);
      if (mapping >= 0)
        close(mapping);
      Stop();
      return false;
    }
    auto* memory = mmap(nullptr, TR_CODEC_CAPACITY, PROT_READ | PROT_WRITE,
                        MAP_SHARED, mapping, 0);
    if (memory == MAP_FAILED) {
      close(child);
      close(mapping);
      Stop();
      return false;
    }
    memory_ = static_cast<uint8_t*>(memory);
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions) != 0) {
      close(child);
      close(mapping);
      Stop();
      return false;
    }
    int error = posix_spawn_file_actions_adddup2(&actions, child, 3);
    if (!error)
      error = posix_spawn_file_actions_adddup2(&actions, mapping, 4);
    if (!error)
      error = posix_spawn_file_actions_addopen(&actions, 0, "/dev/null",
                                               O_RDONLY, 0);
    if (!error)
      error = posix_spawn_file_actions_addopen(&actions, 1, "/dev/null",
                                               O_WRONLY, 0);
    if (!error)
      error = posix_spawn_file_actions_addopen(&actions, 2, "/dev/null",
                                               O_WRONLY, 0);
    if (!error)
      error = posix_spawn_file_actions_addclosefrom_np(&actions, 5);

    // Keep driver configuration, but not authentication/session environment.
    constexpr const char* names[] = {"HOME",
                                     "XDG_RUNTIME_DIR",
                                     "XDG_CACHE_HOME",
                                     "XDG_CONFIG_HOME",
                                     "DISPLAY",
                                     "WAYLAND_DISPLAY",
                                     "LD_LIBRARY_PATH",
                                     "LIBVA_DRIVER_NAME",
                                     "LIBVA_DRIVERS_PATH",
                                     "DRI_PRIME",
                                     "MESA_LOADER_DRIVER_OVERRIDE",
                                     "CUDA_VISIBLE_DEVICES",
                                     "NVIDIA_VISIBLE_DEVICES",
                                     "NVIDIA_DRIVER_CAPABILITIES",
                                     "__NV_PRIME_RENDER_OFFLOAD",
                                     "__GLX_VENDOR_LIBRARY_NAME",
                                     "VK_DRIVER_FILES",
                                     "VK_ICD_FILENAMES",
                                     "VK_ADD_DRIVER_FILES",
                                     "AMD_VULKAN_ICD",
                                     "ASAN_OPTIONS",
                                     "UBSAN_OPTIONS",
                                     "LSAN_OPTIONS"};
    std::vector<std::string> environment;
    for (const auto* name : names)
      if (const auto* value = getenv(name))
        environment.emplace_back(std::string(name) + "=" + value);
    std::vector<char*> env;
    for (auto& entry : environment)
      env.push_back(entry.data());
    env.push_back(nullptr);
    const auto parent = std::to_string(getpid());
    char* argv[] = {const_cast<char*>(executable.c_str()),
                    const_cast<char*>(parent.c_str()), nullptr};
    if (!error)
      error = posix_spawn(&pid_, executable.c_str(), &actions, nullptr, argv,
                          env.data());
    posix_spawn_file_actions_destroy(&actions);
    close(child);
    close(mapping);
    if (error) {
      pid_ = -1;
      Stop();
      return false;
    }
    return true;
  }

  bool Exchange(void* buffer,
                size_t size,
                bool sending,
                std::chrono::steady_clock::time_point deadline) {
    auto* cursor = static_cast<uint8_t*>(buffer);
    while (size) {
      const auto remaining =
          std::chrono::duration_cast<std::chrono::milliseconds>(
              deadline - std::chrono::steady_clock::now())
              .count();
      if (remaining <= 0)
        return false;
      pollfd descriptor{socket_, static_cast<short>(sending ? POLLOUT : POLLIN),
                        0};
      const int ready = poll(&descriptor, 1, static_cast<int>(remaining));
      if (ready < 0 && errno == EINTR)
        continue;
      if (ready <= 0)
        return false;
      const auto count =
          sending ? send(socket_, cursor, size, MSG_NOSIGNAL | MSG_DONTWAIT)
                  : recv(socket_, cursor, size, MSG_DONTWAIT);
      if (count < 0 && (errno == EINTR || errno == EAGAIN))
        continue;
      if (count <= 0)
        return false;
      cursor += count;
      size -= static_cast<size_t>(count);
    }
    return true;
  }

  pid_t pid_ = -1;
  int socket_ = -1;
  uint8_t* memory_ = nullptr;
  uint32_t backend_ = 0;
};

struct Metadata {
  uint32_t timestamp;
  int64_t capture_ms = 0;
  int64_t ntp_ms = 0;
  webrtc::VideoRotation rotation = webrtc::kVideoRotation_0;
  std::optional<webrtc::ColorSpace> color;
};

class Decoder final : public webrtc::VideoDecoder {
 public:
  explicit Decoder(std::unique_ptr<webrtc::VideoDecoder> software)
      : software_(std::move(software)) {}
  ~Decoder() override { Release(); }

  bool Configure(const Settings& settings) override {
    Release();
    configured_ = software_->Configure(settings);
    if (configured_ && !disabled_) {
      tr_codec_request request{};
      request.operation = TR_CODEC_DECODE_INIT;
      process_.Start(request);
    }
    return configured_;
  }
  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return software_->RegisterDecodeCompleteCallback(callback);
  }
  int32_t Release() override {
    process_.Stop();
    pending_.clear();
    configured_ = false;
    needs_keyframe_ = false;
    return software_->Release();
  }
  int32_t Decode(const webrtc::EncodedImage& image,
                 bool missing,
                 int64_t render_time_ms) override {
    if (missing && process_.active())
      Fail();
    if (!configured_ || !callback_)
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    if (process_.active()) {
      if (!image.size() || image.size() > TR_CODEC_CAPACITY ||
          pending_.size() >= TR_CODEC_OUTPUTS) {
        Fail();
      } else {
        tr_codec_request request{};
        request.operation = TR_CODEC_DECODE;
        request.size = static_cast<uint32_t>(image.size());
        request.timestamp = ++sequence_;
        Metadata metadata{image.RtpTimestamp()};
        if (image.ColorSpace())
          metadata.color = *image.ColorSpace();
        pending_.emplace(request.timestamp, metadata);
        memcpy(process_.memory(), image.data(), image.size());
        tr_codec_reply reply{};
        if (process_.Call(request, reply)) {
          std::vector<webrtc::VideoFrame> frames;
          for (uint32_t i = 0; i < reply.count; ++i) {
            const auto& out = reply.outputs[i];
            const auto entry = pending_.find(out.timestamp);
            if (entry == pending_.end()) {
              Fail();
              break;
            }
            auto buffer = webrtc::I420Buffer::Create(out.width, out.height);
            const auto* data = process_.memory() + out.offset;
            const size_t ysize = static_cast<size_t>(out.width) * out.height;
            const int cw = (out.width + 1) / 2;
            const int ch = (out.height + 1) / 2;
            libyuv::I420Copy(data, out.width, data + ysize, cw,
                             data + ysize + static_cast<size_t>(cw) * ch, cw,
                             buffer->MutableDataY(), buffer->StrideY(),
                             buffer->MutableDataU(), buffer->StrideU(),
                             buffer->MutableDataV(), buffer->StrideV(),
                             out.width, out.height);
            auto builder = webrtc::VideoFrame::Builder()
                               .set_video_frame_buffer(buffer)
                               .set_rtp_timestamp(entry->second.timestamp);
            if (entry->second.color)
              builder.set_color_space(*entry->second.color);
            else {
              webrtc::ColorSpace color;
              if (out.primaries >= 0 && out.primaries <= UINT8_MAX)
                color.set_primaries_from_uint8(out.primaries);
              if (out.transfer >= 0 && out.transfer <= UINT8_MAX)
                color.set_transfer_from_uint8(out.transfer);
              if (out.matrix >= 0 && out.matrix <= UINT8_MAX)
                color.set_matrix_from_uint8(out.matrix);
              if (out.range >= 0 && out.range <= UINT8_MAX)
                color.set_range_from_uint8(out.range);
              builder.set_color_space(color);
            }
            frames.push_back(builder.build());
            pending_.erase(entry);
          }
          if (process_.active()) {
            for (auto& frame : frames)
              callback_->Decoded(frame);
            return WEBRTC_VIDEO_CODEC_OK;
          }
        } else {
          Fail();
        }
      }
    }
    if (needs_keyframe_ &&
        image._frameType != webrtc::VideoFrameType::kVideoFrameKey)
      return WEBRTC_VIDEO_CODEC_ERROR;
    const int32_t result = software_->Decode(image, missing, render_time_ms);
    if (result >= 0)
      needs_keyframe_ = false;
    return result;
  }
  int32_t Decode(const webrtc::EncodedImage& image,
                 int64_t render_time_ms) override {
    return Decode(image, false, render_time_ms);
  }
  DecoderInfo GetDecoderInfo() const override {
    if (!process_.active())
      return software_->GetDecoderInfo();
    return DecoderInfo{process_.name(), true};
  }

 private:
  void Fail() {
    process_.Stop();
    pending_.clear();
    disabled_ = true;
    needs_keyframe_ = true;
  }
  std::unique_ptr<webrtc::VideoDecoder> software_;
  Process process_;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  std::map<int64_t, Metadata> pending_;
  int64_t sequence_ = 0;
  bool configured_ = false;
  bool disabled_ = false;
  bool needs_keyframe_ = false;
};

class Encoder final : public webrtc::VideoEncoder {
 public:
  Encoder(std::unique_ptr<webrtc::VideoEncoder> software,
          const webrtc::SdpVideoFormat& format)
      : software_(std::move(software)) {
    const auto mode = format.parameters.find("packetization-mode");
    packetization_ = mode != format.parameters.end() && mode->second == "1"
                         ? webrtc::H264PacketizationMode::NonInterleaved
                         : webrtc::H264PacketizationMode::SingleNalUnit;
    const auto backend =
        format.parameters.find("x-livekit-video-encoder-backend");
    if (backend != format.parameters.end()) {
      if (backend->second == "vaapi")
        preferred_ = TR_CODEC_VAAPI;
      else if (backend->second == "nvenc")
        preferred_ = TR_CODEC_NVIDIA;
    }
  }
  ~Encoder() override { Release(); }

  int32_t InitEncode(const webrtc::VideoCodec* codec,
                     const Settings& settings) override {
    Release();
    const int32_t result = software_->InitEncode(codec, settings);
    if (result != WEBRTC_VIDEO_CODEC_OK)
      return result;
    configured_ = true;
    configuration_ = {};
    configuration_.operation = TR_CODEC_ENCODE_INIT;
    configuration_.width = codec->width;
    configuration_.height = codec->height;
    configuration_.bitrate = codec->startBitrate * 1000;
    configuration_.framerate = codec->maxFramerate;
    bitrate_ = configuration_.bitrate;
    framerate_ = configuration_.framerate;
    attempted_ = codec->numberOfSimulcastStreams > 1 ||
                 codec->H264().numberOfTemporalLayers > 1;
    if (!disabled_ && !attempted_ && configuration_.bitrate) {
      attempted_ = true;
      process_.Start(configuration_, preferred_);
    }
    force_keyframe_ = true;
    return WEBRTC_VIDEO_CODEC_OK;
  }
  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback* callback) override {
    callback_ = callback;
    return software_->RegisterEncodeCompleteCallback(callback);
  }
  int32_t Release() override {
    process_.Stop();
    pending_.clear();
    configured_ = false;
    return software_->Release();
  }
  void SetRates(const RateControlParameters& parameters) override {
    software_->SetRates(parameters);
    if (!bitrate_ && parameters.bitrate.get_sum_bps())
      force_keyframe_ = true;
    bitrate_ = parameters.bitrate.get_sum_bps();
    if (std::isfinite(parameters.framerate_fps) &&
        parameters.framerate_fps >= 1 && parameters.framerate_fps <= 240)
      framerate_ = static_cast<uint32_t>(std::lround(parameters.framerate_fps));
  }
  int32_t Encode(
      const webrtc::VideoFrame& frame,
      const std::vector<webrtc::VideoFrameType>* frame_types) override {
    if (!configured_ || !callback_)
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    if (!bitrate_ ||
        (frame_types && !frame_types->empty() &&
         frame_types->front() == webrtc::VideoFrameType::kEmptyFrame)) {
      callback_->OnFrameDropped(frame.rtp_timestamp(), 0, true);
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    if (!attempted_ && !disabled_) {
      attempted_ = true;
      configuration_.bitrate = bitrate_;
      configuration_.framerate = framerate_;
      process_.Start(configuration_, preferred_);
    }
    if (process_.active()) {
      if (configuration_.bitrate != bitrate_ ||
          configuration_.framerate != framerate_) {
        configuration_.bitrate = bitrate_;
        configuration_.framerate = framerate_;
        tr_codec_reply reply{};
        DropPending();
        force_keyframe_ = true;
        if (!process_.Call(configuration_, reply, 10000))
          Fail();
      }
      const auto pixels = frame.video_frame_buffer()->ToI420();
      const size_t size =
          pixels ? tr_codec_i420_size(pixels->width(), pixels->height()) : 0;
      if (process_.active() && size &&
          pixels->width() == static_cast<int>(configuration_.width) &&
          pixels->height() == static_cast<int>(configuration_.height) &&
          pending_.size() < TR_CODEC_OUTPUTS) {
        tr_codec_request request{};
        request.operation = TR_CODEC_ENCODE;
        request.width = pixels->width();
        request.height = pixels->height();
        request.size = static_cast<uint32_t>(size);
        request.timestamp = ++sequence_;
        request.keyframe =
            force_keyframe_ ||
            (frame_types && !frame_types->empty() &&
             frame_types->front() == webrtc::VideoFrameType::kVideoFrameKey);
        auto* data = process_.memory();
        const size_t ysize =
            static_cast<size_t>(request.width) * request.height;
        const int cw = (request.width + 1) / 2;
        const int ch = (request.height + 1) / 2;
        libyuv::I420Copy(pixels->DataY(), pixels->StrideY(), pixels->DataU(),
                         pixels->StrideU(), pixels->DataV(), pixels->StrideV(),
                         data, request.width, data + ysize, cw,
                         data + ysize + static_cast<size_t>(cw) * ch, cw,
                         request.width, request.height);
        Metadata metadata{frame.rtp_timestamp(), frame.timestamp_us() / 1000,
                          frame.ntp_time_ms(), frame.rotation(),
                          frame.color_space()};
        pending_.emplace(request.timestamp, metadata);
        tr_codec_reply reply{};
        if (process_.Call(request, reply)) {
          std::deque<webrtc::EncodedImage> images;
          for (uint32_t i = 0; i < reply.count; ++i) {
            const auto& out = reply.outputs[i];
            const auto entry = pending_.find(out.timestamp);
            if (entry == pending_.end() || out.width != configuration_.width ||
                out.height != configuration_.height) {
              Fail(request.timestamp);
              break;
            }
            webrtc::EncodedImage image;
            image.SetEncodedData(webrtc::EncodedImageBuffer::Create(
                process_.memory() + out.offset, out.size));
            image._encodedWidth = out.width;
            image._encodedHeight = out.height;
            image.SetRtpTimestamp(entry->second.timestamp);
            image.capture_time_ms_ = entry->second.capture_ms;
            image.ntp_time_ms_ = entry->second.ntp_ms;
            image.rotation_ = entry->second.rotation;
            image.SetColorSpace(entry->second.color);
            image._frameType = out.keyframe
                                   ? webrtc::VideoFrameType::kVideoFrameKey
                                   : webrtc::VideoFrameType::kVideoFrameDelta;
            parser_.ParseBitstream(image);
            image.qp_ = parser_.GetLastSliceQp().value_or(-1);
            images.push_back(std::move(image));
            pending_.erase(entry);
          }
          if (process_.active()) {
            for (const auto& image : images) {
              webrtc::CodecSpecificInfo specific{};
              specific.codecType = webrtc::kVideoCodecH264;
              specific.codecSpecific.H264.packetization_mode = packetization_;
              specific.codecSpecific.H264.temporal_idx = webrtc::kNoTemporalIdx;
              specific.codecSpecific.H264.idr_frame =
                  image._frameType == webrtc::VideoFrameType::kVideoFrameKey;
              callback_->OnEncodedImage(image, &specific);
            }
            force_keyframe_ = false;
            return WEBRTC_VIDEO_CODEC_OK;
          }
        } else {
          Fail(request.timestamp);
        }
      } else if (process_.active()) {
        Fail();
      }
    }
    const std::vector<webrtc::VideoFrameType> keyframe{
        webrtc::VideoFrameType::kVideoFrameKey};
    const int32_t result =
        software_->Encode(frame, force_keyframe_ ? &keyframe : frame_types);
    if (result == WEBRTC_VIDEO_CODEC_OK)
      force_keyframe_ = false;
    return result;
  }
  EncoderInfo GetEncoderInfo() const override {
    auto info = software_->GetEncoderInfo();
    info.supports_simulcast = false;
    if (process_.active()) {
      info.implementation_name = process_.name();
      info.is_hardware_accelerated = true;
      info.supports_native_handle = false;
      info.preferred_pixel_formats = {webrtc::VideoFrameBuffer::Type::kI420};
    }
    return info;
  }
  void SetFecControllerOverride(
      webrtc::FecControllerOverride* controller) override {
    software_->SetFecControllerOverride(controller);
  }
  void OnPacketLossRateUpdate(float loss) override {
    software_->OnPacketLossRateUpdate(loss);
  }
  void OnRttUpdate(int64_t rtt_ms) override { software_->OnRttUpdate(rtt_ms); }
  void OnLossNotification(const LossNotification& notification) override {
    software_->OnLossNotification(notification);
  }

 private:
  void DropPending(int64_t preserve = -1) {
    for (const auto& [sequence, metadata] : pending_)
      if (sequence != preserve && callback_)
        callback_->OnFrameDropped(metadata.timestamp, 0, true);
    pending_.clear();
  }
  void Fail(int64_t preserve = -1) {
    process_.Stop();
    DropPending(preserve);
    disabled_ = true;
    force_keyframe_ = true;
  }
  std::unique_ptr<webrtc::VideoEncoder> software_;
  Process process_;
  webrtc::EncodedImageCallback* callback_ = nullptr;
  webrtc::H264BitstreamParser parser_;
  webrtc::H264PacketizationMode packetization_;
  std::map<int64_t, Metadata> pending_;
  tr_codec_request configuration_{};
  int64_t sequence_ = 0;
  uint32_t preferred_ = 0;
  bool attempted_ = false;
  uint32_t bitrate_ = 0;
  uint32_t framerate_ = 0;
  bool configured_ = false;
  bool disabled_ = false;
  bool force_keyframe_ = true;
};

}  // namespace

bool IsolatedEncodingEnabled() {
  return Enabled("TEAMS_REDIR_HW_ENCODE", "TEAMS_REDIR_VAAPI");
}

std::unique_ptr<webrtc::VideoEncoder> CreateIsolatedH264Encoder(
    std::unique_ptr<webrtc::VideoEncoder> software,
    const webrtc::SdpVideoFormat& format) {
  if (!software || !IsolatedEncodingEnabled())
    return software;
  return std::make_unique<Encoder>(std::move(software), format);
}

std::unique_ptr<webrtc::VideoDecoder> CreateIsolatedH264Decoder(
    std::unique_ptr<webrtc::VideoDecoder> software) {
  if (!software || !Enabled("TEAMS_REDIR_HW_DECODE", "TEAMS_REDIR_HW_VIDEO"))
    return software;
  return std::make_unique<Decoder>(std::move(software));
}

}  // namespace livekit_ffi
