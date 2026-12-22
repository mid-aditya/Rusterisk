//! Codec preference mapping and per-stream negotiation plans.
//!
//! The B2BUA terminates media, so each leg can speak a different codec. The
//! callee leg is offered the endpoint's configured codec list while the caller
//! keeps the codec it offered; the relay transcodes between the two.

use pbx_core::Endpoint;
use pbx_media::codec::{Codec, PayloadCodec};
use pbx_media::dtmf::{
    DEFAULT_TELEPHONE_EVENT_PT, TELEPHONE_EVENT_CLOCK, TELEPHONE_EVENT_ENCODING,
    TELEPHONE_EVENT_FMTP,
};
use pbx_media::sdp::{CodecFormat, SdpSession};

/// Negotiated codecs for one media stream.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StreamPlan {
    /// Codec the caller offered first among the supported ones.
    pub caller: Option<PayloadCodec>,
    /// Codecs advertised to the callee, most preferred first.
    pub callee: Vec<Codec>,
    /// Telephone-event payload type the caller offered.
    pub caller_dtmf: Option<u8>,
    /// Telephone-event payload type the callee accepted (set after the answer).
    pub callee_dtmf: Option<u8>,
}

impl StreamPlan {
    /// Whether this stream needs rewriting and transcoding.
    pub fn transcodes(&self) -> bool {
        !self.callee.is_empty()
    }
}

/// Map configured endpoint codec names to supported codecs, preserving order.
pub fn codecs_from_names(names: &[String]) -> Vec<Codec> {
    let mut codecs = Vec::new();
    for name in names {
        let Some(codec) = Codec::from_encoding_name(name) else {
            continue;
        };
        if !codecs.contains(&codec) {
            codecs.push(codec);
        }
    }
    codecs
}

pub fn endpoint_codecs(endpoint: Option<&Endpoint>) -> Vec<Codec> {
    endpoint
        .map(|endpoint| codecs_from_names(&endpoint.codecs))
        .unwrap_or_default()
}

pub fn format_for(codec: Codec) -> CodecFormat {
    CodecFormat::new(
        codec.payload_type(),
        codec.encoding_name(),
        codec.rtp_clock_rate(),
        1,
    )
}

pub fn format_for_payload(payload: PayloadCodec) -> CodecFormat {
    CodecFormat::new(
        payload.payload_type,
        payload.codec.encoding_name(),
        payload.codec.rtp_clock_rate(),
        1,
    )
}

pub fn formats_for(codecs: &[Codec]) -> Vec<CodecFormat> {
    codecs.iter().copied().map(format_for).collect()
}

pub fn telephone_event_format(payload_type: u8) -> CodecFormat {
    CodecFormat::new(
        payload_type,
        TELEPHONE_EVENT_ENCODING,
        TELEPHONE_EVENT_CLOCK,
        1,
    )
    .with_fmtp(TELEPHONE_EVENT_FMTP)
}

/// Telephone-event payload type advertised by one media section.
pub fn telephone_event_pt(formats: &[CodecFormat]) -> Option<u8> {
    formats
        .iter()
        .find(|format| {
            format
                .encoding
                .eq_ignore_ascii_case(TELEPHONE_EVENT_ENCODING)
        })
        .map(|format| format.payload_type)
}

/// First offered codec this PBX can terminate.
pub fn choose_codec(formats: &[CodecFormat]) -> Option<PayloadCodec> {
    formats.iter().find_map(|format| {
        Codec::from_encoding_name(&format.encoding)
            .map(|codec| PayloadCodec::new(codec, format.payload_type))
    })
}

/// Build the negotiation plan from the caller's SDP offer.
pub fn plan_for_offer(session: &SdpSession, callee_codecs: &[Codec]) -> Vec<StreamPlan> {
    session
        .media
        .iter()
        .map(|media| {
            if media.kind != "audio" || callee_codecs.is_empty() {
                return StreamPlan::default();
            }
            let formats = media.codec_formats();
            match choose_codec(&formats) {
                Some(caller) => StreamPlan {
                    caller: Some(caller),
                    callee: callee_codecs.to_vec(),
                    caller_dtmf: telephone_event_pt(&formats),
                    callee_dtmf: None,
                },
                None => StreamPlan::default(),
            }
        })
        .collect()
}

/// Codec the answering side selected for one stream.
pub fn chosen_from_answer(session: &SdpSession, index: usize) -> Option<PayloadCodec> {
    let media = session.media.get(index)?;
    if media.kind != "audio" {
        return None;
    }
    choose_codec(&media.codec_formats())
}

/// Telephone-event payload type the answering side accepted for one stream.
pub fn answered_dtmf_pt(session: &SdpSession, index: usize) -> Option<u8> {
    let media = session.media.get(index)?;
    if media.kind != "audio" {
        return None;
    }
    telephone_event_pt(&media.codec_formats())
}

/// SDP format overrides that advertise the planned callee codecs.
pub fn offer_overrides(plan: &[StreamPlan]) -> Vec<Option<Vec<CodecFormat>>> {
    plan.iter()
        .map(|stream| {
            stream.transcodes().then(|| {
                let mut formats = formats_for(&stream.callee);
                if stream.caller_dtmf.is_some() {
                    formats.push(telephone_event_format(DEFAULT_TELEPHONE_EVENT_PT));
                }
                formats
            })
        })
        .collect()
}

/// SDP format overrides that present the caller's codec back to the caller.
pub fn answer_overrides(plan: &[StreamPlan], answer: &SdpSession) -> Vec<Option<Vec<CodecFormat>>> {
    plan.iter()
        .enumerate()
        .map(|(index, stream)| {
            if !stream.transcodes() {
                return None;
            }
            let caller = stream.caller?;
            chosen_from_answer(answer, index)?;
            let mut formats = vec![format_for_payload(caller)];
            if let Some(payload_type) = stream.caller_dtmf {
                if answered_dtmf_pt(answer, index).is_some() {
                    formats.push(telephone_event_format(payload_type));
                }
            }
            Some(formats)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(body: &str) -> SdpSession {
        SdpSession::parse(body.as_bytes()).expect("SDP")
    }

    #[test]
    fn maps_codec_names_in_configured_order() {
        let names = vec![
            "opus".to_string(),
            "ulaw".to_string(),
            "OPUS".to_string(),
            "g729".to_string(),
        ];
        assert_eq!(
            codecs_from_names(&names),
            vec![Codec::Opus, Codec::Pcmu],
            "unknown codecs are dropped and duplicates collapsed"
        );
    }

    #[test]
    fn plans_caller_codec_and_callee_preference() {
        let offer = session(
            "v=0\r\nc=IN IP4 192.0.2.10\r\nm=audio 4000 RTP/AVP 0 111 101\r\na=rtpmap:111 opus/48000/2\r\na=rtpmap:101 telephone-event/8000\r\n",
        );
        let plan = plan_for_offer(&offer, &[Codec::Opus]);
        assert_eq!(
            plan,
            vec![StreamPlan {
                caller: Some(PayloadCodec::new(Codec::Pcmu, 0)),
                callee: vec![Codec::Opus],
                caller_dtmf: Some(101),
                callee_dtmf: None,
            }]
        );
        let overrides = offer_overrides(&plan);
        let formats = overrides[0].as_ref().expect("override");
        assert_eq!(formats.len(), 2, "codec plus telephone-event");
        assert_eq!(formats[0].payload_type, 111);
        assert_eq!(formats[0].rtpmap_line(), "a=rtpmap:111 opus/48000");
        assert_eq!(formats[1].payload_type, DEFAULT_TELEPHONE_EVENT_PT);
        assert_eq!(
            formats[1].rtpmap_line(),
            "a=rtpmap:101 telephone-event/8000"
        );
        assert_eq!(formats[1].fmtp_line().as_deref(), Some("a=fmtp:101 0-16"));
    }

    #[test]
    fn mirrors_telephone_event_into_the_answer() {
        let offer = session(
            "v=0\r\nc=IN IP4 192.0.2.10\r\nm=audio 4000 RTP/AVP 0 101\r\na=rtpmap:101 telephone-event/8000\r\n",
        );
        let mut plan = plan_for_offer(&offer, &[Codec::Opus]);
        let answer = session(
            "v=0\r\nc=IN IP4 192.0.2.20\r\nm=audio 5000 RTP/AVP 111 96\r\na=rtpmap:111 opus/48000/2\r\na=rtpmap:96 telephone-event/8000\r\n",
        );
        assert_eq!(answered_dtmf_pt(&answer, 0), Some(96));
        plan[0].callee_dtmf = answered_dtmf_pt(&answer, 0);
        let overrides = answer_overrides(&plan, &answer);
        let formats = overrides[0].as_ref().expect("override");
        assert_eq!(formats[0].payload_type, 0);
        assert_eq!(formats[1].payload_type, 101, "caller keeps its own PT");
        assert_eq!(formats[1].fmtp_line().as_deref(), Some("a=fmtp:101 0-16"));
    }

    #[test]
    fn leaves_streams_untouched_without_callee_preference() {
        let offer = session("v=0\r\nc=IN IP4 192.0.2.10\r\nm=audio 4000 RTP/AVP 0 8\r\n");
        let plan = plan_for_offer(&offer, &[]);
        assert_eq!(plan, vec![StreamPlan::default()]);
        assert!(!plan[0].transcodes());
        assert_eq!(offer_overrides(&plan), vec![None]);
        assert_eq!(answer_overrides(&plan, &offer), vec![None]);
    }

    #[test]
    fn reads_static_and_dynamic_formats() {
        let offer = session(
            "v=0\r\nc=IN IP4 192.0.2.10\r\nm=audio 4000 RTP/AVP 8 9\r\nm=video 5000 RTP/AVP 96\r\n",
        );
        let audio = offer.media[0].codec_formats();
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].encoding, "PCMA");
        assert_eq!(audio[1].encoding, "G722");
        assert_eq!(audio[1].clock_rate, 8_000);
        assert_eq!(plan_for_offer(&offer, &[Codec::Pcmu])[1].caller, None);
    }

    #[test]
    fn picks_codec_from_answer_and_maps_caller_payload_type() {
        let answer = session(
            "v=0\r\nc=IN IP4 192.0.2.20\r\nm=audio 5000 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\n",
        );
        let chosen = chosen_from_answer(&answer, 0).expect("chosen codec");
        assert_eq!(chosen, PayloadCodec::new(Codec::Opus, 111));
        let caller = PayloadCodec::new(Codec::Pcma, 8);
        assert_eq!(format_for_payload(caller).payload_type, 8);
        assert_eq!(
            format_for(Codec::G722).rtpmap_line(),
            "a=rtpmap:9 G722/8000"
        );
    }
}
