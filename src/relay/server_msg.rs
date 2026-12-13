//! The server's messages the relay looks into, and those it writes of its own.

use crate::decode::{Lifecycle, Span};
use crate::net::bits::{BitBuf, BitReader, BitWriter};
use crate::net::messages::{
    NET_SETCONVAR, NET_SIGNONSTATE, SVC_CREATESTRINGTABLE, SVC_SETPAUSE, SVC_UPDATESTRINGTABLE, SVC_USERMESSAGE,
    Signon, TYPE_BITS, set_convar,
};

const USERMESSAGE_RESETHUD: u32 = 6;
/// Where TF2 clients download a map they lack, whatever the server or demo said: often a server
/// long gone, or plain HTTP.
pub(crate) const DOWNLOADS: &str = "https://fastdl.serveme.tf";
const DOWNLOAD_CVAR: &str = "sv_downloadurl";
const USERMESSAGE_VGUIMENU: u32 = 12;

/// The signon state in `msg`, if its type `id` is `net_SignonState`.
pub(super) fn signon_state(id: u8, msg: &BitBuf) -> Option<Signon> {
    if u32::from(id) != NET_SIGNONSTATE {
        return None;
    }
    BitReader::at(msg.bytes(), TYPE_BITS).read_u8().ok().and_then(Signon::from_u8)
}

/// `net_SetConVar` with [`DOWNLOADS`] for `sv_downloadurl`.
pub(super) fn our_downloads() -> BitBuf {
    set_convar(DOWNLOAD_CVAR, DOWNLOADS)
}

/// `msg` with [`DOWNLOADS`] for its `sv_downloadurl`, if it is a `net_SetConVar` that sets one.
/// The other cvars keep their bytes.
pub(super) fn with_our_downloads(id: u8, msg: &BitBuf) -> Option<BitBuf> {
    if u32::from(id) != NET_SETCONVAR {
        return None;
    }
    let mut r = BitReader::at(msg.bytes(), TYPE_BITS);
    let count = r.read_u8().ok()?;
    let mut vars = Vec::with_capacity(count.into());
    for _ in 0..count {
        vars.push((cstring(&mut r)?, cstring(&mut r)?));
    }
    let mut ours = false;
    for (key, value) in &mut vars {
        if key.eq_ignore_ascii_case(DOWNLOAD_CVAR.as_bytes()) {
            *value = DOWNLOADS.as_bytes().to_vec();
            ours = true;
        }
    }
    if !ours {
        return None;
    }
    let mut w = BitWriter::new();
    w.write_bits(NET_SETCONVAR, TYPE_BITS);
    w.write_u8(count);
    for s in vars.iter().flat_map(|(k, v)| [k, v]) {
        w.write_bytes(s);
        w.write_u8(0);
    }
    Some(w.finish())
}

/// The bytes of a NUL-terminated string, as they are.
fn cstring(r: &mut BitReader<'_>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match r.read_u8().ok()? {
            0 => return Some(out),
            c => out.push(c),
        }
    }
}

pub(super) fn is_table_change(id: u8) -> bool {
    matches!(u32::from(id), SVC_CREATESTRINGTABLE | SVC_UPDATESTRINGTABLE)
}

/// The string table changes of a stream.
pub(super) fn table_changes<'a>(bits: &'a BitBuf, life: &'a Lifecycle) -> impl Iterator<Item = BitBuf> + 'a {
    life.spans.iter().filter(|s| is_table_change(s.id)).map(|s| BitReader::slice(bits.bytes(), s.bits.clone()))
}

/// The user message `ResetHUD` (no. 6, one byte of data), as a server sends it in a match: a game
/// client resets every panel of its HUD.
#[cfg(test)]
pub(super) fn reset_hud() -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(SVC_USERMESSAGE, TYPE_BITS);
    w.write_bits(USERMESSAGE_RESETHUD, 8);
    w.write_bits(8, 11); // the length of its data in bits
    w.write_bits(0, 8);
    w.finish()
}

/// The user message `VGUIMenu`: a panel's name, shown or hidden, with no keys.
pub(super) fn vgui_menu(name: &str, show: bool) -> BitBuf {
    let data: Vec<u8> = name.bytes().chain([0, u8::from(show), 0]).collect();
    debug_assert!(data.len() * 8 < 1 << 11, "the length of a user message's data has 11 bits");
    let mut w = BitWriter::new();
    w.write_bits(SVC_USERMESSAGE, TYPE_BITS);
    w.write_bits(USERMESSAGE_VGUIMENU, 8);
    w.write_bits(data.len() as u32 * 8, 11);
    w.write_bytes(&data);
    w.finish()
}

/// Whether the message at `span` is a `ResetHUD`.
pub(crate) fn is_reset_hud(data: &[u8], span: &Span) -> bool {
    u32::from(span.id) == SVC_USERMESSAGE
        && BitReader::at(data, span.bits.start + TYPE_BITS).read_bits(8).is_ok_and(|t| t == USERMESSAGE_RESETHUD)
}

/// `svc_SetPause`.
pub(super) fn set_pause(paused: bool) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(SVC_SETPAUSE, TYPE_BITS);
    w.write_bit(paused);
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convars(vars: &[(&[u8], &[u8])]) -> BitBuf {
        let mut w = BitWriter::new();
        w.write_bits(NET_SETCONVAR, TYPE_BITS);
        w.write_u8(vars.len() as u8);
        for s in vars.iter().flat_map(|(k, v)| [k, v]) {
            w.write_bytes(s);
            w.write_u8(0);
        }
        w.finish()
    }

    /// Only the download URL changes: the other cvars keep their bytes, UTF-8 or not.
    #[test]
    fn the_download_url_is_ours_and_the_rest_as_it_was() {
        let id = NET_SETCONVAR as u8;
        let theirs = convars(&[
            (b"hostname", b"caf\xe9 \xff"),
            (b"SV_DownloadURL", b"http://kansas.serveme.tf\"%"),
            (b"x", b""),
        ]);
        let ours = convars(&[(b"hostname", b"caf\xe9 \xff"), (b"SV_DownloadURL", DOWNLOADS.as_bytes()), (b"x", b"")]);
        assert_eq!(with_our_downloads(id, &theirs).unwrap().bytes(), ours.bytes());
        assert!(with_our_downloads(id, &convars(&[(b"hostname", b"a")])).is_none(), "none to change");
        assert!(with_our_downloads(NET_SIGNONSTATE as u8, &theirs).is_none(), "not a net_SetConVar");
        assert!(with_our_downloads(id, &BitReader::slice(theirs.bytes(), 0..40)).is_none(), "cut short");
    }
}
