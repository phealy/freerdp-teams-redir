#include <dirent.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>

#include <cassert>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <fstream>
#include <iterator>
#include <string>
#include <vector>

#include "api/environment/environment_factory.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_encoder_factory_template.h"
#include "api/video_codecs/video_encoder_factory_template_open_h264_adapter.h"
#include "codec_process.h"
#include "livekit/video_decoder_factory.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"

using Bytes = std::vector<uint8_t>;

static size_t Count(const char* path) {
  DIR* directory = opendir(path);
  assert(directory);
  size_t result = 0;
  while (const auto* entry = readdir(directory))
    if (entry->d_name[0] != '.')
      ++result;
  closedir(directory);
  return result;
}

class Frames final : public webrtc::DecodedImageCallback {
 public:
  int32_t Decoded(webrtc::VideoFrame& frame) override {
    const auto pixels = frame.video_frame_buffer()->ToI420();
    Bytes packed;
    for (int plane = 0; plane < 3; ++plane) {
      const auto* data = plane == 0   ? pixels->DataY()
                         : plane == 1 ? pixels->DataU()
                                      : pixels->DataV();
      const int stride = plane == 0   ? pixels->StrideY()
                         : plane == 1 ? pixels->StrideU()
                                      : pixels->StrideV();
      const int width =
          plane == 0 ? pixels->width() : (pixels->width() + 1) / 2;
      const int height =
          plane == 0 ? pixels->height() : (pixels->height() + 1) / 2;
      for (int y = 0; y < height; ++y)
        packed.insert(packed.end(), data + y * stride,
                      data + y * stride + width);
    }
    images.push_back(std::move(packed));
    timestamps.push_back(frame.rtp_timestamp());
    frames.push_back(frame);
    return 0;
  }
  std::vector<Bytes> images;
  std::vector<uint32_t> timestamps;
  std::vector<webrtc::VideoFrame> frames;
};

static std::vector<Bytes> Inputs(const char* path) {
  std::ifstream file(path, std::ios::binary);
  assert(file);
  const Bytes data{std::istreambuf_iterator<char>(file), {}};
  std::vector<size_t> delimiters;
  for (size_t i = 0; i + 4 < data.size(); ++i) {
    size_t prefix = 0;
    if (data[i] == 0 && data[i + 1] == 0) {
      if (data[i + 2] == 1)
        prefix = 3;
      else if (data[i + 2] == 0 && data[i + 3] == 1)
        prefix = 4;
    }
    if (prefix) {
      if ((data[i + prefix] & 31) == 9)
        delimiters.push_back(i);
      i += prefix;
    }
  }
  assert(!delimiters.empty() && delimiters[0] == 0);
  delimiters.push_back(data.size());
  std::vector<Bytes> frames;
  for (size_t i = 1; i < delimiters.size(); ++i)
    frames.emplace_back(data.begin() + delimiters[i - 1],
                        data.begin() + delimiters[i]);
  return frames;
}

static webrtc::EncodedImage Image(const Bytes& data, size_t index) {
  webrtc::EncodedImage image;
  image.SetEncodedData(
      webrtc::EncodedImageBuffer::Create(data.data(), data.size()));
  image.SetRtpTimestamp(static_cast<uint32_t>(90000 + index * 3000));
  image._frameType = index % 4 == 0 ? webrtc::VideoFrameType::kVideoFrameKey
                                    : webrtc::VideoFrameType::kVideoFrameDelta;
  return image;
}

static std::vector<pid_t> Children() {
  std::ifstream file("/proc/self/task/" + std::to_string(getpid()) +
                     "/children");
  assert(file);
  std::vector<pid_t> children;
  pid_t child;
  while (file >> child)
    children.push_back(child);
  return children;
}

static void SignalWorker(int signal) {
  const auto children = Children();
  assert(children.size() == 1);
  assert(kill(children.front(), signal) == 0);
  siginfo_t status{};
  assert(waitid(P_PID, children.front(), &status,
                (signal == SIGSTOP ? WSTOPPED : WEXITED) | WNOWAIT) == 0);
}

class Encoded final : public webrtc::EncodedImageCallback {
 public:
  void OnFrameDropped(uint32_t, int, bool) override { ++dropped; }
  Result OnEncodedImage(const webrtc::EncodedImage& image,
                        const webrtc::CodecSpecificInfo* info) override {
    assert(info && info->codecType == webrtc::kVideoCodecH264);
    assert(info->codecSpecific.H264.packetization_mode ==
           webrtc::H264PacketizationMode::NonInterleaved);
    images.push_back(image);
    return Result(Result::OK);
  }
  std::deque<webrtc::EncodedImage> images;
  size_t dropped = 0;
};

static webrtc::VideoCodec Codec(int width, int height) {
  webrtc::VideoCodec codec;
  codec.codecType = webrtc::kVideoCodecH264;
  codec.width = width;
  codec.height = height;
  codec.maxFramerate = 30;
  codec.startBitrate = 1200;
  codec.maxBitrate = 2000;
  codec.minBitrate = 30;
  codec.mode = webrtc::VideoCodecMode::kRealtimeVideo;
  codec.SetFrameDropEnabled(false);
  codec.H264()->numberOfTemporalLayers = 1;
  return codec;
}

static void Encoding(const Frames& source, bool hardware) {
  using Factory = webrtc::VideoEncoderFactoryTemplate<
      webrtc::OpenH264EncoderTemplateAdapter>;
  const webrtc::SdpVideoFormat format(
      "H264", {{"profile-level-id", "42e01f"}, {"packetization-mode", "1"}});
  const webrtc::VideoEncoder::Settings settings(
      webrtc::VideoEncoder::Capabilities(false), 1, 1200);
  setenv("TEAMS_REDIR_HW_ENCODE", "1", 1);
  size_t descriptors = 0, threads = 0;
  for (int iteration = 0; iteration < 6; ++iteration) {
    {
      auto encoder = livekit_ffi::CreateIsolatedH264Encoder(
          Factory().Create(webrtc::CreateEnvironment(), format), format);
      assert(encoder && !encoder->GetEncoderInfo().supports_simulcast);
      Encoded encoded;
      Frames decoded;
      auto decoder = webrtc::H264Decoder::Create();
      webrtc::VideoDecoder::Settings decode_settings;
      decode_settings.set_codec_type(webrtc::kVideoCodecH264);
      assert(decoder->Configure(decode_settings));
      decoder->RegisterDecodeCompleteCallback(&decoded);
      for (size_t i = 0; i < source.frames.size(); ++i) {
        const auto& frame = source.frames[i];
        if (i % 4 == 0) {
          auto codec = Codec(frame.width(), frame.height());
          assert(encoder->InitEncode(&codec, settings) == 0);
          assert(encoder->RegisterEncodeCompleteCallback(&encoded) == 0);
          assert(encoder->GetEncoderInfo().is_hardware_accelerated == hardware);
        }
        if (i % 4 == 2) {
          webrtc::VideoBitrateAllocation rate;
          rate.SetBitrate(0, 0, 600000);
          encoder->SetRates(
              webrtc::VideoEncoder::RateControlParameters(rate, 15));
        }
        const size_t before = encoded.images.size();
        assert(encoder->Encode(frame, nullptr) == 0);
        assert(encoder->GetEncoderInfo().is_hardware_accelerated == hardware);
        assert(encoded.images.size() == before + 1);
        const auto& image = encoded.images.back();
        assert(image.RtpTimestamp() == frame.rtp_timestamp());
        assert(image._encodedWidth == static_cast<uint32_t>(frame.width()));
        assert(image._encodedHeight == static_cast<uint32_t>(frame.height()));
        if (i % 4 == 0 || (hardware && i % 4 == 2))
          assert(image._frameType == webrtc::VideoFrameType::kVideoFrameKey);
        assert(decoder->Decode(image, 0) == 0);
        assert(decoded.frames.back().width() == frame.width());
        assert(decoded.frames.back().height() == frame.height());
        assert(decoded.timestamps.back() == frame.rtp_timestamp());
      }
      assert(encoded.dropped == 0);
      webrtc::VideoBitrateAllocation pause;
      encoder->SetRates(webrtc::VideoEncoder::RateControlParameters(pause, 15));
      assert(encoder->Encode(source.frames.back(), nullptr) ==
             WEBRTC_VIDEO_CODEC_NO_OUTPUT);
      assert(encoded.dropped == 1);
      pause.SetBitrate(0, 0, 600000);
      encoder->SetRates(webrtc::VideoEncoder::RateControlParameters(pause, 15));
      assert(encoder->Encode(source.frames.back(), nullptr) == 0);
      assert(encoded.images.back()._frameType ==
             webrtc::VideoFrameType::kVideoFrameKey);
      if (hardware) {
        SignalWorker(SIGSEGV);
        assert(encoder->Encode(source.frames.back(), nullptr) == 0);
        assert(!encoder->GetEncoderInfo().is_hardware_accelerated);
        assert(encoded.images.back()._frameType ==
               webrtc::VideoFrameType::kVideoFrameKey);
        assert(decoder->Decode(encoded.images.back(), 0) == 0);
      }
      assert(encoder->Release() == 0);
    }
    assert(Children().empty());
    if (!iteration) {
      descriptors = Count("/proc/self/fd");
      threads = Count("/proc/self/task");
    } else {
      assert(Count("/proc/self/fd") == descriptors);
      assert(Count("/proc/self/task") == threads);
    }
  }
  unsetenv("TEAMS_REDIR_HW_ENCODE");
}

static void Protocol(const std::vector<Bytes>& inputs,
                     const Frames& reference,
                     const webrtc::VideoDecoder::Settings& settings) {
  const int descriptor = fcntl(STDIN_FILENO, F_DUPFD, 20);
  assert(descriptor == 20);
  setenv("FREERDP_AAD_TOKEN_FD", "20", 1);
  setenv("TEAMS_REDIR_CANARY_AUTH_TOKEN", "synthetic-test-value", 1);
  setenv("TEAMS_REDIR_HW_DECODE", "1", 1);
  for (const auto* mode :
       {"partial-init", "bad-count", "bad-magic", "bad-size", "bad-offset",
        "unknown-timestamp", "truncated", "no-leaks"}) {
    setenv("LIBVA_DRIVER_NAME", mode, 1);
    Frames frames;
    auto decoder =
        livekit_ffi::CreateIsolatedH264Decoder(webrtc::H264Decoder::Create());
    assert(decoder->Configure(settings));
    decoder->RegisterDecodeCompleteCallback(&frames);
    assert(decoder->GetDecoderInfo().is_hardware_accelerated ==
           (std::string(mode) != "partial-init"));
    assert(decoder->Decode(Image(inputs[0], 0), 0) == 0);
    if (std::string(mode) == "no-leaks") {
      assert(decoder->GetDecoderInfo().is_hardware_accelerated);
      assert(frames.images.empty());
    } else {
      assert(!decoder->GetDecoderInfo().is_hardware_accelerated);
      assert(frames.images.back() == reference.images[0]);
    }
    decoder.reset();
    assert(Children().empty());
  }
  close(descriptor);
  unsetenv("FREERDP_AAD_TOKEN_FD");
  unsetenv("TEAMS_REDIR_CANARY_AUTH_TOKEN");
  std::puts(
      "Malformed/fragmented IPC, partial initialization, private "
      "environment/FDs PASS");
}

static void IndependentStreams(const std::vector<Bytes>& inputs,
                               const Frames& reference,
                               const webrtc::VideoDecoder::Settings& settings) {
  setenv("TEAMS_REDIR_HW_DECODE", "1", 1);
  auto first =
      livekit_ffi::CreateIsolatedH264Decoder(webrtc::H264Decoder::Create());
  auto second =
      livekit_ffi::CreateIsolatedH264Decoder(webrtc::H264Decoder::Create());
  Frames a, b;
  assert(first->Configure(settings));
  const auto first_child = Children().front();
  assert(second->Configure(settings));
  assert(Children().size() == 2);
  first->RegisterDecodeCompleteCallback(&a);
  second->RegisterDecodeCompleteCallback(&b);
  assert(first->Decode(Image(inputs[0], 0), 0) == 0);
  assert(second->Decode(Image(inputs[0], 0), 0) == 0);
  assert(kill(first_child, SIGKILL) == 0);
  siginfo_t status{};
  assert(waitid(P_PID, first_child, &status, WEXITED | WNOWAIT) == 0);
  assert(first->Decode(Image(inputs[1], 1), 0) == WEBRTC_VIDEO_CODEC_ERROR);
  assert(second->Decode(Image(inputs[1], 1), 0) == 0);
  assert(second->GetDecoderInfo().is_hardware_accelerated);
  assert(b.images.back() == reference.images[1]);
  assert(first->Decode(Image(inputs[0], 0), 0) == 0);
  assert(a.images.back() == reference.images[0]);
}

int main(int argc, char** argv) {
  assert(argc == 3);
  const bool require_hardware = std::string(argv[2]) == "hardware";
  const auto inputs = Inputs(argv[1]);
  assert(inputs.size() == 16);
  webrtc::VideoDecoder::Settings settings;
  settings.set_codec_type(webrtc::kVideoCodecH264);
  settings.set_number_of_cores(1);
  Frames reference;
  {
    auto software = webrtc::H264Decoder::Create();
    assert(software->Configure(settings));
    assert(software->RegisterDecodeCompleteCallback(&reference) == 0);
    for (size_t i = 0; i < inputs.size(); ++i)
      assert(software->Decode(Image(inputs[i], i), 0) == 0);
  }
  assert(reference.images.size() == inputs.size());
  if (std::string(argv[2]) == "protocol") {
    Protocol(inputs, reference, settings);
    return 0;
  }
  size_t descriptors = 0, threads = 0;
  for (int iteration = 0; iteration < 11; ++iteration) {
    Frames decoded;
    {
      setenv("TEAMS_REDIR_HW_DECODE", "1", 1);
      livekit_ffi::VideoDecoderFactory factory;
      auto decoder = factory.Create(
          webrtc::CreateEnvironment(),
          webrtc::SdpVideoFormat("H264", {{"profile-level-id", "42e01f"},
                                          {"packetization-mode", "1"}}));
      assert(decoder);
      assert(decoder->Configure(settings));
      assert(decoder->GetDecoderInfo().is_hardware_accelerated ==
             require_hardware);
      assert(decoder->RegisterDecodeCompleteCallback(&decoded) == 0);
      for (size_t i = 0; i < inputs.size(); ++i)
        assert(decoder->Decode(Image(inputs[i], i), 0) == 0);
      assert(decoded.images == reference.images);
      assert(decoded.timestamps == reference.timestamps);
      if (require_hardware && iteration % 3 != 2) {
        SignalWorker(iteration == 1 ? SIGSTOP : SIGSEGV);
        const auto start = std::chrono::steady_clock::now();
        assert(decoder->Decode(Image(inputs[1], 1), 0) ==
               WEBRTC_VIDEO_CODEC_ERROR);
        assert(std::chrono::steady_clock::now() - start <
               std::chrono::seconds(3));
        assert(!decoder->GetDecoderInfo().is_hardware_accelerated);
        assert(decoder->Decode(Image(inputs[0], 0), 0) == 0);
        assert(decoded.images.back() == reference.images[0]);
        assert(decoder->Release() == 0);
        assert(decoder->Configure(settings));
        assert(!decoder->GetDecoderInfo().is_hardware_accelerated);
        assert(decoder->Decode(Image(inputs[0], 0), 0) == 0);
      } else if (require_hardware) {
        const Bytes broken{0, 0, 0, 1, 0x65};
        assert(decoder->Decode(Image(broken, 17), 0) ==
               WEBRTC_VIDEO_CODEC_ERROR);
        assert(!decoder->GetDecoderInfo().is_hardware_accelerated);
        assert(decoder->Decode(Image(inputs[1], 1), 0) ==
               WEBRTC_VIDEO_CODEC_ERROR);
        assert(decoded.images.size() == reference.images.size());
        assert(decoder->Decode(Image(inputs[0], 0), 0) == 0);
        assert(decoded.images.back() == reference.images[0]);
      } else {
        assert(Children().empty());
      }
      assert(Children().empty());
      assert(decoder->Release() == 0);
      assert(decoder->Configure(settings));
      assert(decoder->Decode(Image(inputs[0], 0), false, 0) == 0);
      assert(decoded.images.back() == reference.images[0]);
    }
    if (iteration == 0) {
      descriptors = Count("/proc/self/fd");
      threads = Count("/proc/self/task");
    } else {
      assert(Count("/proc/self/fd") == descriptors);
      assert(Count("/proc/self/task") == threads);
    }
  }
  unsetenv("TEAMS_REDIR_HW_DECODE");
  livekit_ffi::VideoDecoderFactory factory;
  auto software = factory.Create(
      webrtc::CreateEnvironment(),
      webrtc::SdpVideoFormat("H264", {{"profile-level-id", "42e01f"},
                                      {"packetization-mode", "1"}}));
  assert(software->Configure(settings));
  assert(!software->GetDecoderInfo().is_hardware_accelerated);
  Encoding(reference, require_hardware);
  if (require_hardware)
    IndependentStreams(inputs, reference, settings);
  assert(Children().empty());
  std::ifstream mappings("/proc/self/maps");
  const std::string libraries{std::istreambuf_iterator<char>(mappings), {}};
  for (const auto* driver : {"iHD_drv_video", "radeonsi_drv_video",
                             "libcuda.so", "libnvidia-encode", "libamfrt"})
    assert(libraries.find(driver) == std::string::npos);
  std::puts(require_hardware ? "VA-API: real GPU pixels/timestamps, resolution "
                               "changes, repeated teardown PASS"
                             : "VA-API unavailable: software "
                               "pixels/timestamps, repeated teardown PASS");
}
