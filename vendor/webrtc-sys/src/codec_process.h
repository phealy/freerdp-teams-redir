#pragma once

#include <memory>

#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_encoder.h"

namespace livekit_ffi {

bool IsolatedEncodingEnabled();
std::unique_ptr<webrtc::VideoEncoder> CreateIsolatedH264Encoder(
    std::unique_ptr<webrtc::VideoEncoder> software,
    const webrtc::SdpVideoFormat& format);
std::unique_ptr<webrtc::VideoDecoder> CreateIsolatedH264Decoder(
    std::unique_ptr<webrtc::VideoDecoder> software);

}  // namespace livekit_ffi
