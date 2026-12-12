//! The local media objects the host creates around a call, and the calls on transceivers and
//! senders it made or negotiated (`teams-redir-call-trace` of 2026-10-31 for the order Teams uses):
//!
//! - `MediaStream.createMediaStream`: `rpcObjectId` is the stream, `rpcArgs[0]` is `{id, constraints}`.
//!   `constraints.audio.deviceId` names a microphone (the same ids `enumerateDevices` returned), which
//!   is captured. No constraints make a stream that only holds tracks.
//! - `MediaStreamTrack.createMediaStreamTrack`: `{mediaStreamRpcObjectId, id, kind, label}`; the
//!   track is the stream's capture track. `onEnabledAttributeChanged([bool])` mutes it, `stop` ends it.
//! - `MediaElement`: the host's stand-in for an `<audio>` tag. Remote audio plays through the
//!   engine's audio device module by itself, so these calls are bookkeeping, and `setSinkId` picks
//!   the output device.
//! - `RTCRtpTransceiver.setDirection`, `RTCRtpSender.replaceTrack`, `RTCDataChannel.close` and
//!   `send`. `send` carries `rpcArgs[0].data` as an array of byte values (seen 2026-10-31); a string
//!   is sent as text.
//!
//! Replies carry no `result` (`msrdc-reply-structures.md` §3d, §3e) [O].

use std::sync::Arc;

use media::{AudioDevice, Direction, Kind, SenderEncoding, Track, VideoConstraints};
use proto::envelope::{self, RpcRequest};
use proto::hresult;
use serde_json::Value;

use crate::devices::{DeviceKind, DeviceSource, resolve};
use crate::peerconnection::{
    Element, PeerConnections, failure, object_id, parse_direction, rtc_error,
};
use crate::redirector::Outcome;

pub const MEDIA_STREAM: &str = "MediaStream";
pub const MEDIA_STREAM_TRACK: &str = "MediaStreamTrack";
pub const MEDIA_ELEMENT: &str = "MediaElement";
pub const TRANSCEIVER: &str = "RTCRtpTransceiver";
pub const SENDER: &str = "RTCRtpSender";
pub const DATA_CHANNEL: &str = "RTCDataChannel";

fn parse_video_rect(value: &Value) -> Option<[i32; 4]> {
    let number = |name| i32::try_from(value.get(name)?.as_i64()?).ok();
    let rect = [
        number("left")?,
        number("top")?,
        number("right")?,
        number("bottom")?,
    ];
    (rect[0] <= rect[2] && rect[1] <= rect[3]).then_some(rect)
}

/// True for the object types this module handles.
pub fn handles(object_type: &str) -> bool {
    matches!(
        object_type,
        MEDIA_STREAM | MEDIA_STREAM_TRACK | MEDIA_ELEMENT | TRANSCEIVER | SENDER | DATA_CHANNEL
    )
}

fn ok(req: &RpcRequest, note: impl Into<String>) -> Outcome {
    Outcome {
        replies: envelope::ok_empty(req).into_iter().collect(),
        note: Some(note.into()),
    }
}

impl PeerConnections {
    pub(crate) fn clip_rect_changed(
        &mut self,
        conn: crate::host::ConnId,
        req: &RpcRequest,
    ) -> Outcome {
        let rect = match req.args_array().first().and_then(Value::as_bool) {
            Some(false) => None,
            Some(true) => {
                let Some(rect) = req.args_array().get(1).and_then(parse_video_rect) else {
                    return failure(req, hresult::E_INVALIDARG, "invalid clip rectangle");
                };
                Some(rect)
            }
            None => return failure(req, hresult::E_INVALIDARG, "invalid clip visibility"),
        };
        if let Some(rect) = rect {
            self.clip_rects.insert(conn, rect);
        } else {
            self.clip_rects.remove(&conn);
        }
        for (&id, element) in &self.elements {
            if element.conn == conn && element.kind == Kind::Video {
                self.surface.occlusion(id as u32, rect);
            }
        }
        ok(req, "application clip exclusion updated")
    }

    /// `None` for methods not handled here.
    pub fn handle_object(
        &mut self,
        conn: crate::host::ConnId,
        devices: &dyn DeviceSource,
        req: &RpcRequest,
    ) -> Option<Outcome> {
        Some(match (req.object_type.as_str(), req.name.as_str()) {
            (MEDIA_STREAM, "createMediaStream") => self.create_media_stream(conn, devices, req),
            (MEDIA_STREAM_TRACK, "createMediaStreamTrack") => self.create_track(req),
            (MEDIA_STREAM_TRACK, "onEnabledAttributeChanged") => self.track_enabled(req),
            (MEDIA_STREAM_TRACK, "stop") => self.track_stop(req),
            (MEDIA_STREAM_TRACK, "applyConstraints") => self.apply_constraints(req),
            (MEDIA_ELEMENT, "createMediaElement") => self.create_element(conn, req),
            (MEDIA_ELEMENT, "shutdown") => self.shutdown_element(req),
            (MEDIA_ELEMENT, "setAttribute") => self.set_attribute(req),
            (MEDIA_ELEMENT, "notifyVisibilityChanged") => self.element_visibility(req),
            (MEDIA_ELEMENT, "notifyObjectFitChanged") => self.element_fit(req),
            (MEDIA_ELEMENT, "notifyTransformChanged") => self.element_transform(req),
            (MEDIA_ELEMENT, "play" | "pause") => self.element_call(req),
            (MEDIA_ELEMENT, "setSinkId") => self.set_sink_id(devices, req),
            (TRANSCEIVER, "setDirection") => self.set_direction(req),
            (TRANSCEIVER, "setCodecPreferences") => self.set_codec_preferences(req),
            (SENDER, "replaceTrack") => self.replace_track(req),
            (SENDER, "setParameters") => self.set_parameters(req),
            (DATA_CHANNEL, "close") => self.close_channel(req),
            (DATA_CHANNEL, "send") => self.send_on_channel(req),
            _ => return None,
        })
    }

    fn create_media_stream(
        &mut self,
        conn: crate::host::ConnId,
        devices: &dyn DeviceSource,
        req: &RpcRequest,
    ) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        if self.local_streams.contains_key(&id) {
            return failure(
                req,
                hresult::ERROR_ALREADY_EXISTS,
                "MediaStream already exists",
            );
        }
        let Some(args) = req.args_array().first() else {
            return failure(req, hresult::E_INVALIDARG, "missing rpcArgs");
        };
        if args["id"].as_str().is_none() {
            return failure(req, hresult::E_INVALIDARG, "missing id");
        }
        let constraints = &args["constraints"];
        let mut tracks = Vec::new();
        let mut note = format!("MediaStream {id}");
        if let Some(audio) = constraints.get("audio").filter(|a| wanted(a)) {
            let device_id = device_id_of(audio);
            let Some(device) = devices
                .list()
                .ok()
                .and_then(|list| resolve(&list, DeviceKind::AudioInput, &device_id))
            else {
                return failure(
                    req,
                    hresult::ERROR_NOT_FOUND,
                    &format!("no microphone \"{device_id}\""),
                );
            };
            let device = AudioDevice {
                id: device.id,
                label: device.label,
            };
            match self.engine.create_audio_capture(&device) {
                Ok(t) => {
                    note = format!("{note}: microphone \"{}\"", device.label);
                    tracks.push(t);
                }
                Err(e) => return rtc_error(req, &e),
            }
        }
        if let Some(video) = constraints.get("video").filter(|v| wanted(v)) {
            let (source, wish) = video_request(video);
            // Teams asks for the screen the same way, with a source id such as `display`.
            if crate::screens::is_screen_source(&source, video) {
                match self.engine.create_screen_capture(wish) {
                    Ok(t) => {
                        note = format!("{note}: screen \"{source}\" {wish:?}");
                        tracks.push(t);
                    }
                    Err(e) => {
                        tracks.iter().for_each(|t| t.stop());
                        return rtc_error(req, &e);
                    }
                }
                self.local_streams.insert(
                    id,
                    crate::peerconnection::LocalStream {
                        conn,
                        tracks,
                        screen: true,
                    },
                );
                return ok(req, note);
            }
            let Some(camera) = devices
                .list()
                .ok()
                .and_then(|list| resolve(&list, DeviceKind::VideoInput, &source))
            else {
                tracks.iter().for_each(|t| t.stop());
                return failure(
                    req,
                    hresult::ERROR_NOT_FOUND,
                    &format!("no camera \"{source}\""),
                );
            };
            match self.engine.create_video_capture(&camera.id, wish) {
                Ok(t) => {
                    note = format!("{note}: camera \"{}\" {wish:?}", camera.label);
                    tracks.push(t);
                }
                Err(e) => {
                    tracks.iter().for_each(|t| t.stop());
                    return rtc_error(req, &e);
                }
            }
        }
        self.local_streams.insert(
            id,
            crate::peerconnection::LocalStream {
                conn,
                tracks,
                screen: false,
            },
        );
        ok(req, note)
    }

    fn create_track(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        if self.local_tracks.contains_key(&id) {
            return failure(
                req,
                hresult::ERROR_ALREADY_EXISTS,
                "MediaStreamTrack already exists",
            );
        }
        let Some(args) = req.args_array().first() else {
            return failure(req, hresult::E_INVALIDARG, "missing rpcArgs");
        };
        let Some(stream_id) = args["mediaStreamRpcObjectId"].as_u64() else {
            return failure(req, hresult::ERROR_NOT_FOUND, "MediaStream not found");
        };
        let Some(stream) = self.local_streams.get(&stream_id) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "MediaStream not found");
        };
        // `kind` says which one when the stream has both a microphone and a camera.
        let kind = match args["kind"].as_str() {
            Some("audio") => Some(Kind::Audio),
            // A screen track says `screenshare` (label "Session Desktop", seen 2026-11-17).
            Some("video" | "screenshare") => Some(Kind::Video),
            _ => None,
        };
        let own = stream
            .tracks
            .iter()
            .find(|t| kind.is_none_or(|k| t.kind() == k))
            .cloned();
        let track = match own {
            Some(t) => t,
            None => {
                // A stream Teams builds for a preview holds no capture of its own: its track is
                // the camera (or microphone) Teams opened last.
                let donor = kind.and_then(|k| {
                    self.local_streams
                        .iter()
                        .filter(|(sid, _)| **sid != stream_id)
                        .filter_map(|(sid, s)| {
                            s.tracks.iter().find(|t| t.kind() == k).map(|t| (*sid, t))
                        })
                        .max_by_key(|(sid, _)| *sid)
                        .map(|(_, t)| t.clone())
                });
                let Some(track) = donor else {
                    return failure(
                        req,
                        hresult::E_NOTIMPL,
                        "the stream has no local track of that kind to wrap",
                    );
                };
                if let Some(s) = self.local_streams.get_mut(&stream_id) {
                    s.tracks.push(track.clone());
                }
                self.refresh_elements(stream_id);
                track
            }
        };
        // Give the engine's track the name Teams gave it (see `rename_local_track`).
        let track = match args["id"].as_str() {
            Some(name) if !name.is_empty() && track.id() != name => {
                match self.engine.rename_local_track(&track, name) {
                    Ok(renamed) => {
                        if let Some(s) = self.local_streams.get_mut(&stream_id) {
                            for t in s.tracks.iter_mut() {
                                if Arc::ptr_eq(t, &track) {
                                    *t = renamed.clone();
                                }
                            }
                        }
                        self.refresh_elements(stream_id);
                        renamed
                    }
                    Err(e) => return rtc_error(req, &e),
                }
            }
            _ => track,
        };
        self.local_tracks
            .insert(id, crate::peerconnection::LocalTrack { track });
        ok(req, format!("MediaStreamTrack {id} of stream {stream_id}"))
    }

    fn local_track(&self, req: &RpcRequest) -> Result<(u64, std::sync::Arc<dyn Track>), Outcome> {
        let id = object_id(req)
            .ok_or_else(|| failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found"))?;
        match self.local_tracks.get(&id) {
            Some(t) => Ok((id, t.track.clone())),
            None => Err(failure(req, hresult::ERROR_NOT_FOUND, "Track not found")),
        }
    }

    fn track_enabled(&mut self, req: &RpcRequest) -> Outcome {
        let (id, track) = match self.local_track(req) {
            Ok(t) => t,
            Err(o) => return o,
        };
        let Some(enabled) = req.args_array().first().and_then(Value::as_bool) else {
            return failure(
                req,
                hresult::E_INVALIDARG,
                "failed to change track enabled state",
            );
        };
        track.set_enabled(enabled);
        ok(req, format!("MediaStreamTrack {id} enabled={enabled}"))
    }

    /// Teams stops a track more than once; the second call is not an error.
    /// `rpcArgs` is an object here (`{"width":416,"height":234,"frameRate":15}`). Teams sends it
    /// to each screen track right after making it, with what it asked for in `createMediaStream`,
    /// and in a meeting to the camera track it sends, whenever the server wants a different size:
    /// mostly far below what the camera gives. A camera that ignored it sent 720p at 30 fps into a
    /// 300 kbit/s budget, and the others saw it frozen (2026-12-07).
    fn apply_constraints(&mut self, req: &RpcRequest) -> Outcome {
        let (id, track) = match self.local_track(req) {
            Ok(t) => t,
            Err(o) => return o,
        };
        let args = match &req.args {
            Value::Array(a) => a.first().cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        let c = VideoConstraints {
            width: constraint_number(&args["width"]).map(|n| n.round() as u32),
            height: constraint_number(&args["height"]).map(|n| n.round() as u32),
            frame_rate: constraint_number(&args["frameRate"]),
        };
        track.apply_constraints(c);
        ok(req, format!("MediaStreamTrack {id} constraints {args}"))
    }

    fn track_stop(&mut self, req: &RpcRequest) -> Outcome {
        let (id, track) = match self.local_track(req) {
            Ok(t) => t,
            Err(o) => return o,
        };
        track.stop();
        ok(req, format!("MediaStreamTrack {id} stopped"))
    }

    fn create_element(&mut self, conn: crate::host::ConnId, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        if self.elements.contains_key(&id) {
            return failure(
                req,
                hresult::ERROR_ALREADY_EXISTS,
                "MediaElement already exists",
            );
        }
        // `["audio", ""]` or `["video", ""]`.
        let kind = match req.args_array().first().and_then(Value::as_str) {
            Some("video") => Kind::Video,
            _ => Kind::Audio,
        };
        self.elements.insert(
            id,
            Element {
                conn,
                kind,
                source: None,
                bound: None,
            },
        );
        if kind == Kind::Video {
            let rect = req.args_array().get(2).and_then(parse_video_rect);
            self.surface.geometry(id as u32, rect, None);
            if let Some(rect) = self.clip_rects.get(&conn) {
                self.surface.occlusion(id as u32, Some(*rect));
            }
        }
        ok(req, format!("MediaElement {id} {}", req.args))
    }

    fn element(&self, req: &RpcRequest) -> Result<u64, Outcome> {
        let id = object_id(req)
            .ok_or_else(|| failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found"))?;
        if self.elements.contains_key(&id) {
            Ok(id)
        } else {
            Err(failure(
                req,
                hresult::ERROR_NOT_FOUND,
                "MediaElement not found",
            ))
        }
    }

    /// Forgets an element: its picture stops and its window closes.
    pub(crate) fn drop_element(&mut self, id: u64) {
        self.unbind(id);
        if let Some(e) = self.elements.remove(&id)
            && e.kind == Kind::Video
        {
            self.surface
                .control(videoipc::Message::Close { window: id as u32 });
        }
    }

    fn shutdown_element(&mut self, req: &RpcRequest) -> Outcome {
        match self.element(req) {
            Ok(id) => {
                self.drop_element(id);
                ok(req, format!("MediaElement {id} shut down"))
            }
            Err(o) => o,
        }
    }

    /// Detaches an element's picture; the window stays, showing its last frame, until it closes.
    fn unbind(&mut self, id: u64) {
        if let Some(e) = self.elements.get_mut(&id) {
            e.source = None;
            if let Some(track) = e.bound.take() {
                track.set_video_sink(None);
            }
        }
    }

    /// `setAttribute(name, value)`. Only `srcObject` does anything: `{rpcObjectType: "MediaStream",
    /// rpcObjectId}` for a stream, or null to detach. The others (`muted`, `autoplay`, `loop`,
    /// `data-vdi_videoid`) are logged.
    fn set_attribute(&mut self, req: &RpcRequest) -> Outcome {
        let id = match self.element(req) {
            Ok(id) => id,
            Err(o) => return o,
        };
        let args = req.args_array();
        if args.first().and_then(Value::as_str) != Some("srcObject") {
            return ok(req, format!("MediaElement {id} setAttribute {}", req.args));
        }
        self.unbind(id);
        let Some(source) = args.get(1).filter(|v| v.is_object()) else {
            return ok(req, format!("MediaElement {id} srcObject cleared"));
        };
        let (Some("MediaStream"), Some(stream)) = (
            source["rpcObjectType"].as_str(),
            source["rpcObjectId"].as_u64(),
        ) else {
            return failure(
                req,
                hresult::E_INVALIDARG,
                "expecting rpcObjectType=MediaStream",
            );
        };
        // Audio plays through the engine whatever is attached, so only a picture needs the stream.
        let known =
            self.local_streams.contains_key(&stream) || self.remote_streams.contains_key(&stream);
        if !known && self.is_video(id) {
            return failure(req, hresult::ERROR_NOT_FOUND, "MediaStream not found");
        }
        if let Some(e) = self.elements.get_mut(&id) {
            e.source = Some(stream);
        }
        let note = self.bind_video(id);
        ok(
            req,
            format!("MediaElement {id} srcObject = stream {stream}{note}"),
        )
    }

    /// Shows the video track of the element's stream, if it has one and none is showing. A
    /// remote stream can get its video track after the element was attached, so this also runs
    /// when a track appears.
    fn bind_video(&mut self, id: u64) -> String {
        let Some(e) = self.elements.get(&id) else {
            return String::new();
        };
        let (Some(stream), Kind::Video, None) = (e.source, e.kind, &e.bound) else {
            return String::new();
        };
        // Each track with whether it is a shared screen.
        let local = self.local_streams.get(&stream);
        let tracks: Vec<(Arc<dyn Track>, bool)> = match local {
            Some(s) => s.tracks.iter().map(|t| (t.clone(), s.screen)).collect(),
            None => self
                .remote_streams
                .get(&stream)
                .into_iter()
                .flatten()
                .filter_map(|n| {
                    let t = self.remote_tracks.get(n)?;
                    Some((t.clone(), self.screen_tracks.contains(n)))
                })
                .collect(),
        };
        let local = local.is_some();
        let Some((track, screen)) = tracks.into_iter().rfind(|(t, _)| t.kind() == Kind::Video)
        else {
            return ", no video track yet".into();
        };
        let window = id as u32;
        // Before the first frame, so the helper knows where the picture goes when it opens one.
        self.surface
            .control(videoipc::Message::Screen { window, screen });
        self.surface.control(videoipc::Message::Title {
            window,
            title: match (local, screen) {
                (true, true) => "Teams: your shared screen".into(),
                (true, false) => "Teams: your camera".into(),
                (false, true) => "Teams: shared screen".into(),
                (false, false) => "Teams call video".into(),
            },
        });
        let surface = self.surface.clone();
        track.set_video_sink(Some(Arc::new(move |f| surface.frame(window, f))));
        if let Some(e) = self.elements.get_mut(&id) {
            e.bound = Some(track);
        }
        ", showing its video".into()
    }

    /// A video track arrived for `stream`: elements that were waiting for one can show it now,
    /// and ones that show an older track of the stream switch to the newest.
    pub(crate) fn refresh_elements(&mut self, stream: u64) {
        let newest = self
            .remote_streams
            .get(&stream)
            .into_iter()
            .flatten()
            .filter_map(|t| self.remote_tracks.get(t))
            .rfind(|t| t.kind() == Kind::Video)
            .map(|t| t.id());
        let stale: Vec<u64> = self
            .elements
            .iter()
            .filter(|(_, e)| {
                e.source == Some(stream)
                    && match (&e.bound, &newest) {
                        (None, _) => true,
                        (Some(b), Some(n)) => b.id() != *n,
                        (Some(_), None) => false,
                    }
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(track) = self.elements.get_mut(&id).and_then(|e| e.bound.take()) {
                track.set_video_sink(None);
            }
            self.bind_video(id);
        }
    }

    /// `notifyVisibilityChanged`: whether the video is on screen in the host's window. The
    /// argument is a boolean, or an object or string that says so; anything else is ignored.
    fn element_visibility(&mut self, req: &RpcRequest) -> Outcome {
        let id = match self.element(req) {
            Ok(id) => id,
            Err(o) => return o,
        };
        let first = req.args_array().first().unwrap_or(&req.args);
        let visible = match first {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.as_str() {
                "visible" | "true" => Some(true),
                "hidden" | "false" => Some(false),
                _ => None,
            },
            Value::Object(o) => ["visible", "isVisible"]
                .iter()
                .find_map(|k| o.get(*k).and_then(Value::as_bool)),
            _ => None,
        };
        if let (Some(visible), true) = (visible, self.is_video(id)) {
            let mapping = req.args_array().get(1).and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| v.as_u64())
            });
            if let Some(mapping) = mapping {
                self.surface.geometry(id as u32, None, Some(mapping));
            }
            self.surface.control(videoipc::Message::Visible {
                window: id as u32,
                visible,
            });
        }

        ok(
            req,
            format!("MediaElement {id} visibility {} -> {visible:?}", req.args),
        )
    }

    /// `notifyObjectFitChanged`: `fill`, `contain`, `cover` or `scale-down`.
    fn element_fit(&mut self, req: &RpcRequest) -> Outcome {
        let id = match self.element(req) {
            Ok(id) => id,
            Err(o) => return o,
        };
        let name = req
            .args_array()
            .first()
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(fit) = videoipc::Fit::from_css(name) else {
            return failure(
                req,
                hresult::E_INVALIDARG,
                "unsupported value for objectFit",
            );
        };
        if self.is_video(id) {
            self.surface.control(videoipc::Message::Fit {
                window: id as u32,
                fit,
            });
        }
        ok(req, format!("MediaElement {id} object-fit {name}"))
    }

    /// `notifyTransformChanged`: a CSS transform string. Only the mirror (`scaleX(-1)`) is used.
    fn element_transform(&mut self, req: &RpcRequest) -> Outcome {
        let id = match self.element(req) {
            Ok(id) => id,
            Err(o) => return o,
        };
        let transform = req
            .args_array()
            .first()
            .and_then(Value::as_str)
            .unwrap_or("");
        let mirrored = transform.replace(' ', "").contains("scaleX(-1)");
        if self.is_video(id) {
            self.surface.control(videoipc::Message::Mirror {
                window: id as u32,
                mirrored,
            });
        }
        ok(req, format!("MediaElement {id} transform {transform:?}"))
    }

    fn is_video(&self, id: u64) -> bool {
        self.elements
            .get(&id)
            .is_some_and(|e| e.kind == Kind::Video)
    }

    /// `play` and `pause` need nothing: a picture shows as soon as it is bound.
    fn element_call(&mut self, req: &RpcRequest) -> Outcome {
        match self.element(req) {
            Ok(id) => ok(req, format!("MediaElement {id} {} {}", req.name, req.args)),
            Err(o) => o,
        }
    }

    /// The argument layout was never seen, so the output device is the first string in the
    /// arguments that names one; anything else is logged and ignored.
    fn set_sink_id(&mut self, devices: &dyn DeviceSource, req: &RpcRequest) -> Outcome {
        let id = match self.element(req) {
            Ok(id) => id,
            Err(o) => return o,
        };
        let list = devices.list().unwrap_or_default();
        let device = strings(&req.args).into_iter().find_map(|s| {
            list.iter()
                .find(|d| d.kind == DeviceKind::AudioOutput && d.id == s)
        });
        let Some(device) = device else {
            return ok(
                req,
                format!(
                    "MediaElement {id} setSinkId {}: not an output device, ignored",
                    req.args
                ),
            );
        };
        let target = AudioDevice {
            id: device.id.clone(),
            label: device.label.clone(),
        };
        match self.engine.set_playout_device(&target) {
            Ok(()) => ok(
                req,
                format!("MediaElement {id} plays on \"{}\"", target.label),
            ),
            Err(e) => rtc_error(req, &e),
        }
    }

    fn set_direction(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        let Some(at) = self.transceiver_ids.get(&id).copied() else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Transceiver not found");
        };
        let direction = req
            .args_array()
            .first()
            .and_then(|a| a["direction"].as_str())
            .and_then(parse_direction);
        let sending = matches!(direction, Some(Direction::SendRecv | Direction::SendOnly));
        let handle = self.handle_for(at, sending);
        let (Some(direction), Some(handle)) = (direction, handle) else {
            return failure(
                req,
                hresult::E_INVALIDARG,
                "failed to set direction on transceiver",
            );
        };
        match handle.set_direction(direction) {
            Ok(()) => ok(req, format!("transceiver {id} {}", direction.as_str())),
            Err(_) => failure(
                req,
                hresult::E_FAIL,
                "failed to set direction on transceiver",
            ),
        }
    }

    /// `rpcArgs[0].codecs`: `{mimeType, clockRate, sdpFmtpLine, channels}` entries, taken from the
    /// capabilities this client reported.
    fn set_codec_preferences(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        let Some(at) = self.transceiver_ids.get(&id).copied() else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Transceiver not found");
        };
        let codecs: Vec<media::CodecCapability> = req
            .args_array()
            .first()
            .and_then(|a| a["codecs"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|c| {
                Some(media::CodecCapability {
                    mime_type: c["mimeType"].as_str()?.to_owned(),
                    clock_rate: c["clockRate"].as_u64(),
                    channels: c["channels"].as_u64().map(|n| n as u16),
                    sdp_fmtp_line: c["sdpFmtpLine"].as_str().map(str::to_owned),
                })
            })
            .collect();
        let Some(handle) = self
            .pcs
            .get(&at.pc)
            .and_then(|pc| pc.transceivers.get(at.index))
            .map(|r| r.handle.clone())
        else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Transceiver not found");
        };
        let count = codecs.len();
        match handle.set_codec_preferences(codecs) {
            Ok(()) => ok(req, format!("transceiver {id}: {count} codec preferences")),
            Err(e) => rtc_error(req, &e),
        }
    }

    fn replace_track(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        let Some(at) = self.sender_ids.get(&id).copied() else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Sender not found");
        };
        let track = match req
            .args_array()
            .first()
            .and_then(|a| a["trackRpcObjectId"].as_u64())
            .filter(|n| *n != 0)
        {
            None => None,
            Some(n) => match self.local_tracks.get(&n) {
                Some(t) => Some(t.track.clone()),
                None => return failure(req, hresult::ERROR_NOT_FOUND, "Track not found"),
            },
        };
        let Some(handle) = self.handle_for(at, track.is_some()) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Sender not found");
        };
        let note = match &track {
            Some(t) => format!("sender {id} now sends {}", t.id()),
            None => format!("sender {id} cleared"),
        };
        match handle.set_sender_track(track) {
            Ok(()) => ok(req, note),
            Err(e) => rtc_error(req, &e),
        }
    }

    /// `[{"parameters":{"encodings":[{"active":true,"maxBitrate":306000}]}}]`: Teams caps the
    /// camera's bit rate and scale this way, one field per call, next to `applyConstraints`.
    fn set_parameters(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        let Some(at) = self.sender_ids.get(&id).copied() else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Sender not found");
        };
        let first = req
            .args_array()
            .first()
            .map(|a| &a["parameters"]["encodings"][0]);
        let Some(e) = first.filter(|e| e.is_object()) else {
            return failure(req, hresult::E_INVALIDARG, "no encodings in setParameters");
        };
        let encoding = SenderEncoding {
            active: e["active"].as_bool(),
            max_bitrate: e["maxBitrate"].as_f64().map(|n| n.max(0.0) as u64),
            max_framerate: e["maxFramerate"].as_f64(),
            scale_resolution_down_by: e["scaleResolutionDownBy"].as_f64(),
        };
        let Some(handle) = self.handle_for(at, false) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "Sender not found");
        };
        match handle.set_sender_encoding(encoding) {
            Ok(()) => ok(req, format!("sender {id} encoding {e}")),
            Err(err) => rtc_error(req, &err),
        }
    }

    fn send_on_channel(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        let Some(channel) = self.channels.get(&id).map(|c| c.channel.clone()) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "data channel not found");
        };
        let data = req.args_array().first().map(|a| &a["data"]);
        let (bytes, binary) = match data {
            Some(Value::Array(items)) => {
                let bytes: Option<Vec<u8>> = items
                    .iter()
                    .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                    .collect();
                match bytes {
                    Some(b) => (b, true),
                    None => {
                        return failure(
                            req,
                            hresult::E_INVALIDARG,
                            "No data found in data channel send method",
                        );
                    }
                }
            }
            Some(Value::String(text)) => (text.clone().into_bytes(), false),
            _ => {
                return failure(
                    req,
                    hresult::E_INVALIDARG,
                    "No data found in data channel send method",
                );
            }
        };
        match channel.send(&bytes, binary) {
            Ok(()) => ok(
                req,
                format!("RTCDataChannel {id}: sent {} bytes", bytes.len()),
            ),
            Err(e) => rtc_error(req, &e),
        }
    }

    fn close_channel(&mut self, req: &RpcRequest) -> Outcome {
        let Some(id) = object_id(req) else {
            return failure(req, hresult::ERROR_NOT_FOUND, "rpcObjectId field not found");
        };
        match self.channels.get(&id) {
            Some(c) => {
                c.channel.close();
                ok(req, format!("RTCDataChannel {id} closed"))
            }
            None => failure(req, hresult::ERROR_NOT_FOUND, "data channel not found"),
        }
    }
}

/// A constraint that asks for something: not absent, `null` or `false`.
fn wanted(v: &Value) -> bool {
    !v.is_null() && *v != Value::Bool(false)
}

/// The device a constraint names, as the string it is in `deviceId` / `sourceId`, or in
/// `{exact: ..}` / `{ideal: ..}` form. Empty for none.
fn id_in(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(o) => ["exact", "ideal"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_str))
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

fn device_id_of(constraint: &Value) -> String {
    ["deviceId", "sourceId"]
        .iter()
        .map(|k| id_in(&constraint[*k]))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// A number in a constraint: a plain number, or `{exact | ideal | max | min}`, in that order of
/// preference.
fn number_in(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Object(o) => ["exact", "ideal", "max", "min"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_f64)),
        _ => None,
    }
}

/// The camera and mode a `video` constraint asks for. Two shapes seen in the Windows add-in
/// (`teams-optimization-windows-rpc-handlers.md`): `video.mandatory.{minWidth, maxWidth, minHeight,
/// maxHeight, maxFrameRate, sourceId}` and `video.{deviceId, width, height, frameRate}`.
fn video_request(video: &Value) -> (String, VideoConstraints) {
    let mandatory = &video["mandatory"];
    let source = [device_id_of(video), device_id_of(mandatory)]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let pick = |plain: &str, max: &str, min: &str| {
        number_in(&video[plain])
            .or_else(|| number_in(&mandatory[max]))
            .or_else(|| number_in(&mandatory[min]))
    };
    let wish = VideoConstraints {
        width: pick("width", "maxWidth", "minWidth").map(|n| n as u32),
        height: pick("height", "maxHeight", "minHeight").map(|n| n as u32),
        frame_rate: number_in(&video["frameRate"])
            .or_else(|| number_in(&mandatory["maxFrameRate"])),
    };
    (source, wish)
}

/// Every string in a JSON value, depth first.
fn strings(v: &Value) -> Vec<&str> {
    match v {
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a.iter().flat_map(strings).collect(),
        Value::Object(o) => o.values().flat_map(strings).collect(),
        _ => Vec::new(),
    }
}

/// A constraint value: a number, or an object with `exact`, `max` or `ideal` (in that order of
/// preference), as in `getUserMedia`.
fn constraint_number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| {
            ["exact", "max", "ideal"]
                .iter()
                .find_map(|k| v[*k].as_f64())
        })
        .filter(|n| n.is_finite() && *n > 0.0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use media::fake::{FakeEngine, FakeTrack};
    use serde_json::json;

    use super::*;
    use crate::devices::fake::*;
    use crate::peerconnection::PeerConnections;

    #[test]
    fn geometry_parser_rejects_reversed_and_out_of_range_rectangles() {
        assert_eq!(
            parse_video_rect(&json!({"left":-100,"top":0,"right":100,"bottom":50})),
            Some([-100, 0, 100, 50])
        );
        assert!(parse_video_rect(&json!({"left":100,"top":0,"right":0,"bottom":50})).is_none());
        assert!(
            parse_video_rect(&json!({"left":0,"top":0,"right":4294967296u64,"bottom":50}))
                .is_none()
        );
        assert!(parse_video_rect(&json!({"left":0,"top":0,"right":5})).is_none());
    }

    #[test]
    fn header_clipping_is_connection_scoped_and_inherited_by_new_video() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct Sink(Mutex<Vec<(u32, Option<[i32; 4]>)>>);
        impl crate::video::VideoSurface for Sink {
            fn occlusion(&self, window: u32, rect: Option<[i32; 4]>) {
                self.0.lock().unwrap().push((window, rect));
            }
            fn frame(&self, _: u32, _: &media::VideoFrame) {}
            fn control(&self, _: videoipc::Message) {}
        }
        let sink = Arc::new(Sink::default());
        let mut r = rig();
        r.0.surface = sink.clone();
        let request = |args: &str| {
            proto::envelope::parse_request(&format!(
                r#"{{"rpcObjectType":"RDWebRTCRedirector","rpcName":"notifyClipRectChanged","rpcArgs":{args}}}"#
            )).unwrap()
        };
        let header = [0, 32, 1507, 92];
        r.0.clip_rect_changed(
            1,
            &request(r#"[true,{"left":0,"top":32,"right":1507,"bottom":92}]"#),
        );
        call(
            &mut r,
            "MediaElement",
            7,
            "createMediaElement",
            r#"["video",""]"#,
        );
        assert_eq!(*sink.0.lock().unwrap(), vec![(7, Some(header))]);
        r.0.elements.get_mut(&7).unwrap().conn = 2;
        call(
            &mut r,
            "MediaElement",
            8,
            "createMediaElement",
            r#"["video",""]"#,
        );
        r.0.clip_rect_changed(1, &request("[false]"));
        assert_eq!(sink.0.lock().unwrap().last(), Some(&(8, None)));
        let count = sink.0.lock().unwrap().len();
        for invalid in [
            r#"[true,{"left":10,"top":32,"right":0,"bottom":92}]"#,
            r#"[true,{"left":0,"top":32,"right":4294967296,"bottom":92}]"#,
            r#"["true",{}]"#,
        ] {
            r.0.clip_rect_changed(1, &request(invalid));
        }
        assert_eq!(sink.0.lock().unwrap().len(), count);
        r.0.clip_rect_changed(
            1,
            &request(r#"[true,{"left":0,"top":32,"right":1507,"bottom":92}]"#),
        );
        r.0.conn_closed(1);
        call(
            &mut r,
            "MediaElement",
            9,
            "createMediaElement",
            r#"["video",""]"#,
        );
        assert_eq!(sink.0.lock().unwrap().last(), Some(&(8, Some(header))));
    }

    #[test]
    fn visibility_forwards_the_full_geometry_mapping_token() {
        use std::sync::Mutex;
        struct Sink(Mutex<Vec<u64>>);
        impl crate::video::VideoSurface for Sink {
            fn geometry(&self, _: u32, _: Option<[i32; 4]>, mapping: Option<u64>) {
                if let Some(id) = mapping {
                    self.0.lock().unwrap().push(id);
                }
            }
            fn frame(&self, _: u32, _: &media::VideoFrame) {}
            fn control(&self, _: videoipc::Message) {}
        }
        let sink = Arc::new(Sink(Mutex::new(Vec::new())));
        let mut r = rig();
        r.0.surface = sink.clone();
        call(
            &mut r,
            "MediaElement",
            7,
            "createMediaElement",
            r#"["video","",{"left":0,"top":0,"right":0,"bottom":0}]"#,
        );
        call(
            &mut r,
            "MediaElement",
            7,
            "notifyVisibilityChanged",
            r#"[true,"9223415772510227732"]"#,
        );
        assert_eq!(*sink.0.lock().unwrap(), vec![9223415772510227732]);
    }

    fn rig() -> (PeerConnections, FakeDevices) {
        let defer: crate::peerconnection::Defer = Arc::new(|_| ());
        (
            PeerConnections::new(
                Arc::new(FakeEngine::default()),
                defer,
                Arc::new(crate::video::NullSurface),
                true,
            ),
            FakeDevices(Ok(vec![mic("m", true), speaker("s", true), camera("cam1")])),
        )
    }

    fn call(
        rig: &mut (PeerConnections, FakeDevices),
        object: &str,
        id: u64,
        name: &str,
        args: &str,
    ) -> Value {
        let req = proto::envelope::parse_request(&format!(
            r#"{{"rpcCallId":1,"rpcObjectType":"{object}","rpcObjectId":{id},"rpcName":"{name}","rpcArgs":{args}}}"#
        ))
        .unwrap();
        let o = rig.0.handle_object(1, &rig.1, &req).expect("handled");
        serde_json::from_str(&o.replies[0]).unwrap()
    }

    fn fake(t: &Arc<dyn Track>) -> &FakeTrack {
        t.as_any().downcast_ref::<FakeTrack>().unwrap()
    }

    /// What Teams sent when "Session Desktop" was shared (2026-11-17): several screen streams with
    /// no source, `screenshare` tracks, and `applyConstraints` on each. All of them are the screen.
    #[test]
    fn sharing_the_session_desktop_makes_screen_tracks() {
        let mut r = rig();
        let stream = r#"[{"id":"8bf5","constraints":{"video":{"resizeMode":"none","width":{"max":1920},"height":{"max":1080},"frameRate":15}}}]"#;
        for (s, t) in [(1553, 1554), (1555, 1556)] {
            assert_eq!(
                call(&mut r, "MediaStream", s, "createMediaStream", stream)["hr"],
                json!(0)
            );
            // The screen capture (the fake names it by the frame rate), not a camera.
            assert_eq!(r.0.local_streams[&s].tracks[0].id(), "screen-15");
            let track = format!(
                r#"[{{"mediaStreamRpcObjectId":{s},"id":"8eb0","kind":"screenshare","label":"Session Desktop"}}]"#
            );
            assert_eq!(
                call(
                    &mut r,
                    "MediaStreamTrack",
                    t,
                    "createMediaStreamTrack",
                    &track
                )["hr"],
                json!(0)
            );
            assert_eq!(r.0.local_tracks[&t].track.kind(), Kind::Video);
            let applied = call(
                &mut r,
                "MediaStreamTrack",
                t,
                "applyConstraints",
                r#"{"width":1920,"height":1080,"frameRate":15,"resizeMode":"none"}"#,
            );
            assert_eq!(applied["hr"], json!(0), "{applied}");
        }
        assert_eq!(r.0.local_streams[&1553].tracks[0].id(), "8eb0");
        let missing = call(&mut r, "MediaStreamTrack", 9, "applyConstraints", "{}");
        assert_ne!(missing["hr"], json!(0));
    }

    /// 2026-12-07, a meeting: Teams turned the camera down to what the server budgeted, and the
    /// add-in ignored it, so the others saw a frozen picture. Both calls now reach the engine.
    #[test]
    fn a_meeting_turns_the_camera_down_and_the_sender_follows() {
        let mut r = rig();
        let stream = r#"[{"id":"c","constraints":{"video":{"mandatory":{"sourceId":"cam1","maxWidth":1280,"maxHeight":720,"maxFrameRate":30}}}}]"#;
        assert_eq!(
            call(&mut r, "MediaStream", 157, "createMediaStream", stream)["hr"],
            json!(0)
        );
        call(
            &mut r,
            "MediaStreamTrack",
            158,
            "createMediaStreamTrack",
            r#"[{"mediaStreamRpcObjectId":157,"id":"52b4","kind":"video"}]"#,
        );
        let applied = call(
            &mut r,
            "MediaStreamTrack",
            158,
            "applyConstraints",
            r#"{"width":416,"height":234,"frameRate":15}"#,
        );
        assert_eq!(applied["hr"], json!(0), "{applied}");
        assert_eq!(
            fake(&r.0.local_tracks[&158].track).constraints(),
            Some(VideoConstraints {
                width: Some(416),
                height: Some(234),
                frame_rate: Some(15.0),
            })
        );
        // The getUserMedia shapes work too.
        call(
            &mut r,
            "MediaStreamTrack",
            158,
            "applyConstraints",
            r#"{"width":{"ideal":640},"height":{"max":360},"frameRate":{"exact":30}}"#,
        );
        assert_eq!(
            fake(&r.0.local_tracks[&158].track).constraints(),
            Some(VideoConstraints {
                width: Some(640),
                height: Some(360),
                frame_rate: Some(30.0),
            })
        );

        let pc = proto::envelope::parse_request(
            r#"{"rpcCallId":1,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"createPeerConnection","rpcArgs":[{"sdpSemantics":"unified-plan"},{}]}"#,
        )
        .unwrap();
        r.0.handle(1, &pc).expect("handled");
        let add = proto::envelope::parse_request(
            r#"{"rpcCallId":2,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"addTransceiver","rpcArgs":[{"kind":"video","direction":"sendrecv","transceiverRpcObjectId":116,"senderRpcObjectId":117,"receiverRpcObjectId":118}]}"#,
        )
        .unwrap();
        r.0.handle(1, &add).expect("handled");
        for args in [
            r#"[{"parameters":{"encodings":[{"active":true,"maxBitrate":306000}]}}]"#,
            r#"[{"parameters":{"encodings":[{"active":true,"scaleResolutionDownBy":1.1}]}}]"#,
        ] {
            let set = call(&mut r, "RTCRtpSender", 117, "setParameters", args);
            assert_eq!(set["hr"], json!(0), "{set}");
        }
        let h = r.0.pcs[&3].transceivers[0].handle.clone();
        let fake_t = h
            .as_any()
            .downcast_ref::<media::fake::FakeTransceiver>()
            .unwrap();
        // The second call kept the first one's bit rate.
        assert_eq!(
            *fake_t.encoding.lock().unwrap(),
            SenderEncoding {
                active: Some(true),
                max_bitrate: Some(306000),
                max_framerate: None,
                scale_resolution_down_by: Some(1.1),
            }
        );
        let unknown = call(&mut r, "RTCRtpSender", 9, "setParameters", "[{}]");
        assert_eq!(unknown["errorDetails"], json!("Sender not found"));
        let empty = call(&mut r, "RTCRtpSender", 117, "setParameters", "[{}]");
        assert_ne!(empty["hr"], json!(0));
    }

    #[test]
    fn a_stream_with_a_microphone_and_a_camera_has_both_and_tracks_pick_by_kind() {
        let mut r = rig();
        let args = r#"[{"id":"s","constraints":{"audio":{"deviceId":"m"},"video":{"deviceId":"default","width":{"ideal":1280},"height":{"ideal":720},"frameRate":{"max":30}}}}]"#;
        assert_eq!(
            call(&mut r, "MediaStream", 34, "createMediaStream", args)["hr"],
            json!(0)
        );
        assert_eq!(r.0.local_streams[&34].tracks.len(), 2);
        let video = call(
            &mut r,
            "MediaStreamTrack",
            35,
            "createMediaStreamTrack",
            r#"[{"mediaStreamRpcObjectId":34,"id":"t","kind":"video"}]"#,
        );
        let audio = call(
            &mut r,
            "MediaStreamTrack",
            36,
            "createMediaStreamTrack",
            r#"[{"mediaStreamRpcObjectId":34,"id":"u","kind":"audio"}]"#,
        );
        assert_eq!(
            (video["hr"].clone(), audio["hr"].clone()),
            (json!(0), json!(0))
        );
        assert_eq!(r.0.local_tracks[&35].track.kind(), Kind::Video);
        assert_eq!(r.0.local_tracks[&36].track.kind(), Kind::Audio);
        // Disabling the video track reaches the camera, and stopping ends it.
        call(
            &mut r,
            "MediaStreamTrack",
            35,
            "onEnabledAttributeChanged",
            "[false]",
        );
        assert!(!fake(&r.0.local_tracks[&35].track).enabled());
        assert!(fake(&r.0.local_tracks[&36].track).enabled());
        call(&mut r, "MediaStreamTrack", 35, "stop", "[]");
        assert!(fake(&r.0.local_tracks[&35].track).stopped());
    }

    #[test]
    fn video_requests_name_cameras_in_either_shape() {
        let mut r = rig();
        let a = call(
            &mut r,
            "MediaStream",
            1,
            "createMediaStream",
            r#"[{"id":"a","constraints":{"video":{"deviceId":{"exact":"cam1"}}}}]"#,
        );
        let b = call(
            &mut r,
            "MediaStream",
            2,
            "createMediaStream",
            r#"[{"id":"b","constraints":{"video":{"mandatory":{"sourceId":"cam1","maxWidth":640,"maxHeight":360,"maxFrameRate":15}}}}]"#,
        );
        let c = call(
            &mut r,
            "MediaStream",
            3,
            "createMediaStream",
            r#"[{"id":"c","constraints":{"video":true}}]"#,
        );
        assert_eq!(
            [a["hr"].clone(), b["hr"].clone(), c["hr"].clone()],
            [json!(0), json!(0), json!(0)]
        );
        let t = &r.0.local_streams[&1].tracks[0];
        assert_eq!(t.id(), "camera-cam1");
        let missing = call(
            &mut r,
            "MediaStream",
            4,
            "createMediaStream",
            r#"[{"id":"d","constraints":{"video":{"deviceId":"nope"}}}]"#,
        );
        assert_eq!(missing["errorDetails"], json!("no camera \"nope\""));
        assert_eq!(missing["hr"], json!(hresult::ERROR_NOT_FOUND as i32));
        // The screen is asked for like a camera with a source id of `display`, or of the screen
        // `getScreensAsync` listed; it goes to the screen capture, not to a camera.
        for (id, source) in [(5, "display"), (6, "1")] {
            let screen = call(
                &mut r,
                "MediaStream",
                id,
                "createMediaStream",
                &format!(
                    r#"[{{"id":"e","constraints":{{"video":{{"mandatory":{{"sourceId":"{source}","maxFrameRate":5}}}}}}}}]"#
                ),
            );
            assert_eq!(screen["hr"], json!(0), "{screen}");
            assert_eq!(r.0.local_streams[&id].tracks[0].id(), "screen-5");
        }
    }

    #[test]
    fn constraint_parsing() {
        let (src, w) = video_request(
            &json!({"deviceId":{"ideal":"x"},"width":{"min":320,"ideal":1280},"height":720,"frameRate":{"max":24}}),
        );
        assert_eq!(src, "x");
        assert_eq!(
            (w.width, w.height, w.frame_rate),
            (Some(1280), Some(720), Some(24.0))
        );
        let (src, w) = video_request(
            &json!({"mandatory":{"sourceId":"y","minWidth":640,"maxWidth":1920,"maxFrameRate":30}}),
        );
        assert_eq!(src, "y");
        assert_eq!(
            (w.width, w.height, w.frame_rate),
            (Some(1920), None, Some(30.0))
        );
        let (src, w) = video_request(&json!(true));
        assert_eq!(src, "");
        assert_eq!(w, VideoConstraints::default());
        assert!(
            wanted(&json!({}))
                && wanted(&json!(true))
                && !wanted(&json!(false))
                && !wanted(&Value::Null)
        );
    }

    #[test]
    fn codec_preferences_reach_the_transceiver() {
        let mut r = rig();
        let pc = proto::envelope::parse_request(
            r#"{"rpcCallId":1,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"createPeerConnection","rpcArgs":[{}]}"#,
        )
        .unwrap();
        r.0.handle(1, &pc).unwrap();
        let add = proto::envelope::parse_request(
            r#"{"rpcCallId":2,"rpcObjectType":"RTCPeerConnection","rpcObjectId":3,"rpcName":"addTransceiver","rpcArgs":[{"kind":"video","transceiverRpcObjectId":7,"senderRpcObjectId":8,"receiverRpcObjectId":9}]}"#,
        )
        .unwrap();
        r.0.handle(1, &add).unwrap();
        let ok = call(
            &mut r,
            "RTCRtpTransceiver",
            7,
            "setCodecPreferences",
            r#"[{"codecs":[{"mimeType":"video/H264","clockRate":90000,"sdpFmtpLine":"packetization-mode=1"},{"mimeType":"video/rtx","clockRate":90000}]}]"#,
        );
        assert_eq!(ok["hr"], json!(0));
        let bad = call(
            &mut r,
            "RTCRtpTransceiver",
            7,
            "setCodecPreferences",
            r#"[{"codecs":[{"mimeType":"audio/nonsense"}]}]"#,
        );
        assert_eq!(bad["hr"], json!(hresult::E_FAIL as i32));
        let unknown = call(
            &mut r,
            "RTCRtpTransceiver",
            99,
            "setCodecPreferences",
            r#"[{"codecs":[]}]"#,
        );
        assert_eq!(unknown["errorDetails"], json!("Transceiver not found"));
    }
}
