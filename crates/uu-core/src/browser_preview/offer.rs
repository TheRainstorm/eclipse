//! A browser offers all of its codecs and may hide local interface addresses
//! behind mDNS names. The preview accepts one receive-only video track on the
//! authenticated HTTPS peer. No provided name is resolved.
use anyhow::{ensure, Context, Result};
use std::net::IpAddr;
use webrtc::{
    peer_connection::sdp::session_description::RTCSessionDescription,
    sdp::description::common::Attribute,
};

const MAX_SDP: usize = 64 * 1024;

fn payload_attribute<'a>(attrs: &'a [Attribute], name: &str, pt: &str) -> Option<&'a str> {
    let mut values = attrs
        .iter()
        .filter(|a| a.key == name)
        .filter_map(|a| a.value.as_deref()?.split_once(' '))
        .filter(|(payload, _)| *payload == pt)
        .map(|(_, v)| v);
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn h264_baseline(attrs: &[Attribute], pt: &str) -> bool {
    if !pt.parse::<u8>().is_ok_and(|n| n <= 127)
        || !payload_attribute(attrs, "rtpmap", pt)
            .is_some_and(|v| v.eq_ignore_ascii_case("H264/90000"))
    {
        return false;
    }
    let Some(fmtp) = payload_attribute(attrs, "fmtp", pt) else {
        return false;
    };
    let mut parameters = std::collections::HashMap::new();
    for item in fmtp.split(';') {
        let Some((key, value)) = item.trim().split_once('=') else {
            return false;
        };
        if parameters.insert(key, value).is_some() {
            return false;
        }
    }
    // Match the existing sender's Baseline 42/00 profile; level 3.0
    // accommodates the default 360p30. Keep the browser's actual payload ID.
    parameters.get("packetization-mode") == Some(&"1")
        && parameters.get("level-asymmetry-allowed") == Some(&"1")
        && parameters
            .get("profile-level-id")
            .and_then(|v| hex::decode(v).ok())
            .is_some_and(|bytes| {
                bytes.len() == 3 && bytes[0] == 0x42 && bytes[1] == 0 && bytes[2] >= 30
            })
}

pub(super) fn normalize(raw: String, peer: IpAddr) -> Result<RTCSessionDescription> {
    ensure!(
        raw.len() <= MAX_SDP && raw.lines().count() <= 512,
        "offer too large"
    );
    let mut sdp = RTCSessionDescription::offer(raw)?.unmarshal()?;
    ensure!(
        sdp.media_descriptions.len() == 1,
        "expected one video receiver"
    );
    let media = &mut sdp.media_descriptions[0];
    ensure!(
        media.media_name.media == "video"
            && media.media_name.port.value != 0
            && media
                .media_name
                .protos
                .join("/")
                .eq_ignore_ascii_case("UDP/TLS/RTP/SAVPF"),
        "unsupported browser media"
    );
    let attrs = || sdp.attributes.iter().chain(&media.attributes);
    let directions: Vec<_> = attrs()
        .filter(|a| {
            matches!(
                a.key.as_str(),
                "recvonly" | "sendonly" | "inactive" | "sendrecv"
            )
        })
        .collect();
    ensure!(
        directions.len() == 1
            && directions[0].key == "recvonly"
            && media.attributes.iter().any(|a| a.key == "rtcp-mux"),
        "preview requires recvonly video with rtcp-mux"
    );
    ensure!(
        attrs().all(|a| !a.key.to_ascii_lowercase().contains("eclipse")
            && a.key != "remote-candidates"
            && a.key != "ice-lite"),
        "unsupported session extension"
    );
    ensure!(
        sdp.attributes.iter().all(|a| a.key != "candidate"),
        "session-level candidate not permitted"
    );
    let payload = media
        .media_name
        .formats
        .iter()
        .find(|pt| h264_baseline(&media.attributes, pt))
        .cloned()
        .context("no compatible H264 Baseline mode 1")?;
    let mut candidates = Vec::new();
    for value in media
        .attributes
        .iter()
        .filter(|a| a.key == "candidate")
        .filter_map(|a| a.value.as_deref())
    {
        let f: Vec<_> = value.split_ascii_whitespace().collect();
        ensure!(f.len() >= 8 && f[6] == "typ", "invalid ICE candidate");
        if f[1] != "1" || !f[2].eq_ignore_ascii_case("udp") || f[7] != "host" {
            continue;
        }
        ensure!(
            f[0].len() <= 64 && f[3].parse::<u32>().is_ok(),
            "invalid ICE candidate fields"
        );
        let port = f[5].parse::<u16>()?;
        ensure!(port != 0, "invalid candidate port");
        match f[4].parse::<IpAddr>() {
            Ok(ip) if ip.is_ipv4() != peer.is_ipv4() => continue,
            Ok(ip) => ensure!(
                !ip.is_unspecified() && !ip.is_multicast(),
                "invalid host candidate"
            ),
            Err(_) => ensure!(
                f[4].len() <= 253
                    && f[4].to_ascii_lowercase().ends_with(".local")
                    && f[4]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
                "invalid browser candidate name"
            ),
        }
        // The address comes only from the authenticated TLS connection. ICE
        // still requires its credential for this specific candidate pair.
        let candidate = format!("{} 1 udp {} {peer} {port} typ host", f[0], f[3]);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
        ensure!(candidates.len() <= 32, "too many usable candidates");
    }
    ensure!(!candidates.is_empty(), "no usable UDP host candidates");
    media.media_name.formats = vec![payload.clone()];
    media.attributes.retain(|a| match a.key.as_str() {
        "candidate" | "end-of-candidates" => false,
        "rtpmap" | "fmtp" | "rtcp-fb" => a
            .value
            .as_deref()
            .and_then(|v| v.split_ascii_whitespace().next())
            .is_some_and(|pt| pt == payload || (pt == "*" && a.key == "rtcp-fb")),
        _ => true,
    });
    for value in candidates {
        media
            .attributes
            .push(Attribute::new("candidate".into(), Some(value)));
    }
    media
        .attributes
        .push(Attribute::new("end-of-candidates".into(), None));
    RTCSessionDescription::offer(sdp.marshal()).map_err(Into::into)
}
