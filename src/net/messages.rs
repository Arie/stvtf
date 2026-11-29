//! Message type ids, and outbound client message bodies as bit streams.

use super::bits::{BitBuf, BitWriter};

// Message types (`net_*` either way, `clc_*` from a client, `svc_*` from a server).
pub const NET_NOP: u32 = 0;
pub const NET_DISCONNECT: u32 = 1;
pub const NET_FILE: u32 = 2;
pub const NET_TICK: u32 = 3;
pub const NET_STRINGCMD: u32 = 4;
pub const NET_SETCONVAR: u32 = 5;
pub const NET_SIGNONSTATE: u32 = 6;
pub const CLC_CLIENTINFO: u32 = 8;
pub const CLC_MOVE: u32 = 9;
pub const CLC_VOICEDATA: u32 = 10;
pub const CLC_BASELINEACK: u32 = 11;
pub const CLC_LISTENEVENTS: u32 = 12;
pub const CLC_RESPONDCVARVALUE: u32 = 13;
pub const CLC_CMDKEYVALUES: u32 = 16;
pub const SVC_SERVERINFO: u32 = 8;
pub const SVC_CLASSINFO: u32 = 10;
pub const SVC_SETPAUSE: u32 = 11;
pub const SVC_CREATESTRINGTABLE: u32 = 12;
pub const SVC_UPDATESTRINGTABLE: u32 = 13;
pub const SVC_VOICEDATA: u32 = 15;
pub const SVC_SOUNDS: u32 = 17;
pub const SVC_FIXANGLE: u32 = 19;
pub const SVC_BSPDECAL: u32 = 21;
pub const SVC_USERMESSAGE: u32 = 23;
pub const SVC_ENTITYMESSAGE: u32 = 24;
pub const SVC_GAMEEVENT: u32 = 25;
pub const SVC_PACKETENTITIES: u32 = 26;
pub const SVC_TEMPENTITIES: u32 = 27;
/// Bits of a net message's type.
pub const TYPE_BITS: usize = 6;
const FRAME_TIME_BITS: usize = 16;
/// The custom files (sprays) a client can say it has (`MAX_CUSTOM_FILES`).
const MAX_CUSTOM_FILES: usize = 4;
/// The reason a client gives when it disconnects on its own.
const GOODBYE: &str = "Disconnect by user.";

/// Signon states (`SIGNONSTATE_*` in the engine). Ordered, so `>=` compares progress.
#[derive(Copy, Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum Signon {
    None = 0,
    Challenge = 1,
    Connected = 2,
    New = 3,
    PreSpawn = 4,
    Spawn = 5,
    Full = 6,
    ChangeLevel = 7,
}

impl Signon {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Signon::None,
            1 => Signon::Challenge,
            2 => Signon::Connected,
            3 => Signon::New,
            4 => Signon::PreSpawn,
            5 => Signon::Spawn,
            6 => Signon::Full,
            7 => Signon::ChangeLevel,
            _ => return None,
        })
    }
}

const USERINFO: &[(&str, &str)] = &[
    ("cl_team", "default"),
    ("cl_class", "default"),
    ("cl_interp_ratio", "2"),
    ("cl_interp", "0.1"),
    ("cl_spec_mode", "1"),
    ("name", ""),
    ("cl_interpolate", "1"),
    ("tv_nochat", "0"),
    ("cl_language", "english"),
    ("rate", "80000"),
    ("cl_cmdrate", "66"),
    ("cl_updaterate", "66"),
    ("net_maxroutable", "1260"),
];

fn write_signonstate(w: &mut BitWriter, state: Signon, spawncount: i32) {
    w.write_bits(NET_SIGNONSTATE, TYPE_BITS);
    w.write_u8(state as u8);
    w.write_i32(spawncount);
}

/// `net_SetConVar(userinfo)` followed by `net_SignonState(CONNECTED, -1)`.
pub fn connected_reply(name: &str) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(NET_SETCONVAR, TYPE_BITS);
    w.write_u8(u8::try_from(USERINFO.len()).expect("internal error: USERINFO has over 255 entries"));
    for (k, v) in USERINFO {
        w.write_string(k);
        w.write_string(if *k == "name" { name } else { v });
    }
    write_signonstate(&mut w, Signon::Connected, -1);
    w.finish()
}

/// `clc_ClientInfo` (with the build's `SendTable` CRC) followed by `net_SignonState(NEW)`.
pub fn client_info(spawncount: i32, sendtable_crc: u32, replay_bit: bool) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(CLC_CLIENTINFO, TYPE_BITS);
    w.write_i32(spawncount);
    w.write_bits(sendtable_crc, 32);
    w.write_bit(true); // is HLTV
    w.write_i32(0); // friends id
    w.write_string("");
    for _ in 0..MAX_CUSTOM_FILES {
        w.write_bit(false); // none in this slot
    }
    if replay_bit {
        w.write_bit(false);
    }
    write_signonstate(&mut w, Signon::New, spawncount);
    w.finish()
}

pub fn signonstate(state: Signon, spawncount: i32) -> BitBuf {
    let mut w = BitWriter::new();
    write_signonstate(&mut w, state, spawncount);
    w.finish()
}

pub fn disconnect(reason: &str) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(NET_DISCONNECT, TYPE_BITS);
    w.write_string(reason);
    w.finish()
}

/// `net_Disconnect` as a client leaving on its own sends it.
pub fn goodbye() -> BitBuf {
    disconnect(GOODBYE)
}

/// `svc_FixAngle`: the client looks at `angles` (pitch, yaw, roll) at once.
pub fn fix_angle(angles: [f32; 3]) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(SVC_FIXANGLE, TYPE_BITS);
    w.write_bit(false); // not relative to where it looks
    for a in angles {
        w.write_bits(((f64::from(a) * 65536.0 / 360.0) as i64 & 0xffff) as u32, 16);
    }
    w.finish()
}

/// `net_SetConVar`: the server's `value` of one replicated cvar.
pub fn set_convar(name: &str, value: &str) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(NET_SETCONVAR, TYPE_BITS);
    w.write_bits(1, 8);
    w.write_string(name);
    w.write_string(value);
    w.finish()
}

/// The tick a client acks to ask for a full update.
pub const FULL_UPDATE_TICK: i32 = -1;

/// Acking the server tick is what moves the server's delta reference forward.
pub fn tick(tick: i32) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(NET_TICK, TYPE_BITS);
    w.write_i32(tick);
    // Host frame time and its deviation, which the server only shows in its net graph.
    w.write_bits(0, FRAME_TIME_BITS);
    w.write_bits(0, FRAME_TIME_BITS);
    w.finish()
}

/// One message stream wrapped as a single-block reliable region.
pub fn reliable_region(body: &BitBuf, subchannel: u8) -> BitBuf {
    let mut w = BitWriter::new();
    w.write_bits(u32::from(subchannel), super::reliable::SUBCHANNEL_BITS);
    w.write_bit(true); // messages follow
    w.write_bit(false); // in one block
    w.write_bit(false); // uncompressed
    w.write_varint32(u32::try_from(body.bytes().len()).expect("internal error: a client message is over 4 GiB"));
    w.write_bytes(body.bytes());
    w.write_bit(false); // no files
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bits::BitReader;
    use crate::net::reliable::Reassembler;

    #[test]
    fn reliable_region_roundtrips_through_reassembler() {
        let body = signonstate(Signon::Full, 1234);
        let region = reliable_region(&body, 3);
        let parsed = Reassembler::default().feed(region.bytes(), 0).unwrap();
        assert_eq!(parsed.subchannel, 3);
        let mut r = BitReader::new(&parsed.completed[0]);
        assert_eq!(r.read_bits(6).unwrap(), NET_SIGNONSTATE);
        assert_eq!(r.read_u8().unwrap(), 6);
        assert_eq!(r.read_i32().unwrap(), 1234);
    }

    #[test]
    fn client_info_layout() {
        let info = client_info(7, 0x5FCD_4733, true);
        let mut r = BitReader::new(info.bytes());
        assert_eq!(r.read_bits(6).unwrap(), CLC_CLIENTINFO);
        assert_eq!(r.read_i32().unwrap(), 7);
        assert_eq!(r.read_bits(32).unwrap(), 0x5FCD_4733);
        assert!(r.read_bit().unwrap());
        assert_eq!(r.read_i32().unwrap(), 0);
        assert_eq!(r.read_string(8).unwrap(), "");
        assert_eq!(r.read_bits(5).unwrap(), 0);
        assert_eq!(r.read_bits(6).unwrap(), NET_SIGNONSTATE);
        assert_eq!(r.read_u8().unwrap(), 3);
        assert_eq!(r.read_i32().unwrap(), 7);
        assert_eq!(r.pos(), info.nbits());
    }

    #[test]
    fn connected_reply_carries_name() {
        let reply = connected_reply("stv.tf");
        let mut r = BitReader::new(reply.bytes());
        assert_eq!(r.read_bits(6).unwrap(), NET_SETCONVAR);
        let n = r.read_u8().unwrap();
        let mut found = false;
        for _ in 0..n {
            let k = r.read_string(64).unwrap();
            let v = r.read_string(64).unwrap();
            if k == "name" {
                found = v == "stv.tf";
            }
        }
        assert!(found);
        assert_eq!(r.read_bits(6).unwrap(), NET_SIGNONSTATE);
        assert_eq!(r.read_u8().unwrap(), 2);
    }
}
