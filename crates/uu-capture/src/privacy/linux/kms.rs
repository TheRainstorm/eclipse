//! Read-only observation of the final hardware gamma stage; never take DRM master.
use anyhow::{ensure, Context, Result};
use drm::{
    control::{crtc, property, Device as ControlDevice},
    Device as DrmDevice,
};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::fd::{AsFd, BorrowedFd},
    sync::Arc,
};

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl DrmDevice for Card {}
impl ControlDevice for Card {}

pub(super) struct Output {
    card: Arc<Card>,
    crtc: crtc::Handle,
    lut: property::Handle,
}

impl Output {
    pub fn blob(&self) -> Result<u64> {
        let props = self.card.get_properties(self.crtc)?;
        let blob = props
            .iter()
            .find_map(|(p, val)| (*p == self.lut).then_some(*val));
        blob.context("hardware gamma property disappeared")
    }
    pub fn is_default(&self, blob: u64) -> Result<bool> {
        if blob == 0 {
            return Ok(true);
        }
        let bytes = self.card.get_property_blob(blob)?;
        let count = bytes.len() / 8;
        if count < 2 || bytes.len() % 8 != 0 {
            return Ok(false);
        }
        Ok(bytes.chunks_exact(8).enumerate().all(|(i, e)| {
            let expected = (i as u64 * 65535 / (count - 1) as u64) as u16;
            e[..6]
                .chunks_exact(2)
                .all(|c| u16::from_ne_bytes([c[0], c[1]]).abs_diff(expected) <= 1)
        }))
    }
    pub fn is_black(&self, blob: u64) -> Result<bool> {
        if blob == 0 {
            return Ok(false);
        }
        let bytes = self.card.get_property_blob(blob)?;
        // struct drm_color_lut contains three u16 channels and one reserved u16.
        Ok(bytes.len() >= 16
            && bytes.len() % 8 == 0
            && bytes.chunks_exact(8).all(|entry| entry[..6] == [0; 6]))
    }
}

pub(super) fn outputs() -> Result<BTreeMap<String, Output>> {
    let mut outputs = BTreeMap::new();
    for entry in fs::read_dir("/dev/dri")? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix("card"))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let card = Arc::new(Card(File::open(entry.path())?));
        card.set_client_capability(drm::ClientCapability::Atomic, true)?;
        for connector in card.resource_handles()?.connectors() {
            let connector = card.get_connector(*connector, false)?;
            let Some(encoder) = connector.current_encoder() else {
                continue;
            };
            let Some(crtc) = card.get_encoder(encoder)?.crtc() else {
                continue;
            };
            if card.get_crtc(crtc)?.mode().is_none() {
                continue;
            }
            let properties = card.get_properties(crtc)?;
            let mut lut = None;
            for (property, _) in &properties {
                if card.get_property(*property)?.name().to_bytes() == b"GAMMA_LUT" {
                    lut = Some(*property);
                    break;
                }
            }
            let row = Output {
                card: card.clone(),
                crtc,
                lut: lut.context("active display lacks an observable hardware gamma LUT")?,
            };
            ensure!(
                outputs.insert(connector.to_string(), row).is_none(),
                "ambiguous hardware connector name"
            );
        }
    }
    ensure!(!outputs.is_empty(), "no active DRM displays");
    Ok(outputs)
}
