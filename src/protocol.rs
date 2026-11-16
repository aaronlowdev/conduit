pub const HASH_WIDTH_IN_BYTES: usize = 32;

use anyhow::{Context, Result, bail};
use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::LazyLock;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::trace;

type ProtocolVersion = u8;
const _PROTO_V0: u8 = 0u8;
const PROTO_V1: u8 = 1u8;

pub const CURRENT_PROTO_VERSION: ProtocolVersion = PROTO_V1;

pub type Digest = [u8; HASH_WIDTH_IN_BYTES];

#[derive(Deserialize, Serialize, Debug)]
pub enum Hello {
    ControlChannelHello(ProtocolVersion, Digest), // sha256sum(service name) or a nonce
    DataChannelHello(ProtocolVersion, Digest),    // token provided by CreateDataChannel
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Auth(pub Digest);

#[derive(Deserialize, Serialize, Debug)]
pub enum Ack {
    Ok,
    ServiceNotExist,
    AuthFailed,
}

impl std::fmt::Display for Ack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Ack::Ok => "Ok",
                Ack::ServiceNotExist => "Service not exist",
                Ack::AuthFailed => "Incorrect token",
            }
        )
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub enum ControlChannelCmd {
    CreateDataChannel,
    HeartBeat,
}

#[derive(Deserialize, Serialize, Debug)]
pub enum DataChannelCmd {
    StartForwardTcp,
    StartForwardUdp,
}

type UdpPacketLen = u16; // `u16` should be enough for any practical UDP traffic on the Internet
#[derive(Deserialize, Serialize, Debug)]
struct UdpHeader {
    from: SocketAddr,
    len: UdpPacketLen,
}

#[derive(Debug)]
pub struct UdpTraffic {
    pub from: SocketAddr,
    pub data: Bytes,
}

impl UdpTraffic {
    pub async fn write<T: AsyncWrite + Unpin>(&self, writer: &mut T) -> Result<()> {
        let hdr = UdpHeader {
            from: self.from,
            len: self.data.len() as UdpPacketLen,
        };

        let v = bincode::serialize(&hdr).unwrap();

        trace!("Write {:?} of length {}", hdr, v.len());
        writer.write_u8(v.len() as u8).await?;
        writer.write_all(&v).await?;

        writer.write_all(&self.data).await?;

        Ok(())
    }

    #[allow(dead_code)]
    pub async fn write_slice<T: AsyncWrite + Unpin>(
        writer: &mut T,
        from: SocketAddr,
        data: &[u8],
    ) -> Result<()> {
        let hdr = UdpHeader {
            from,
            len: data.len() as UdpPacketLen,
        };

        let v = bincode::serialize(&hdr).unwrap();

        trace!("Write {:?} of length {}", hdr, v.len());
        writer.write_u8(v.len() as u8).await?;
        writer.write_all(&v).await?;

        writer.write_all(data).await?;

        Ok(())
    }

    pub async fn read<T: AsyncRead + Unpin>(reader: &mut T, hdr_len: u8) -> Result<UdpTraffic> {
        let mut buf = vec![0u8; hdr_len as usize];
        reader
            .read_exact(&mut buf)
            .await
            .with_context(|| "Failed to read udp header")?;

        let hdr: UdpHeader =
            bincode::deserialize(&buf).with_context(|| "Failed to deserialize UdpHeader")?;

        trace!("hdr {:?}", hdr);

        let mut data = BytesMut::new();
        data.resize(hdr.len as usize, 0);
        reader.read_exact(&mut data).await?;

        Ok(UdpTraffic {
            from: hdr.from,
            data: data.freeze(),
        })
    }
}

pub fn digest(data: &[u8]) -> Digest {
    use sha2::{Digest, Sha256};
    let d = Sha256::new().chain_update(data).finalize();
    d.into()
}

struct PacketLength {
    hello: usize,
    ack: usize,
    auth: usize,
    c_cmd: usize,
    d_cmd: usize,
}

impl PacketLength {
    pub fn new() -> PacketLength {
        let username = "default";
        let d = digest(username.as_bytes());
        let hello = bincode::serialized_size(&Hello::ControlChannelHello(CURRENT_PROTO_VERSION, d))
            .unwrap() as usize;
        let c_cmd =
            bincode::serialized_size(&ControlChannelCmd::CreateDataChannel).unwrap() as usize;
        let d_cmd = bincode::serialized_size(&DataChannelCmd::StartForwardTcp).unwrap() as usize;
        let ack = Ack::Ok;
        let ack = bincode::serialized_size(&ack).unwrap() as usize;

        let auth = bincode::serialized_size(&Auth(d)).unwrap() as usize;
        PacketLength {
            hello,
            ack,
            auth,
            c_cmd,
            d_cmd,
        }
    }
}

static PACKET_LEN: LazyLock<PacketLength> = LazyLock::new(PacketLength::new);

pub async fn read_hello<T: AsyncRead + AsyncWrite + Unpin>(conn: &mut T) -> Result<Hello> {
    let mut buf = vec![0u8; PACKET_LEN.hello];
    conn.read_exact(&mut buf)
        .await
        .with_context(|| "Failed to read hello")?;
    let hello = bincode::deserialize(&buf).with_context(|| "Failed to deserialize hello")?;

    match hello {
        Hello::ControlChannelHello(v, _) => {
            if v != CURRENT_PROTO_VERSION {
                bail!(
                    "Protocol version mismatched. Expected {}, got {}. Please update `conduit`.",
                    CURRENT_PROTO_VERSION,
                    v
                );
            }
        }
        Hello::DataChannelHello(v, _) => {
            if v != CURRENT_PROTO_VERSION {
                bail!(
                    "Protocol version mismatched. Expected {}, got {}. Please update `conduit`.",
                    CURRENT_PROTO_VERSION,
                    v
                );
            }
        }
    }

    Ok(hello)
}

pub async fn read_auth<T: AsyncRead + AsyncWrite + Unpin>(conn: &mut T) -> Result<Auth> {
    let mut buf = vec![0u8; PACKET_LEN.auth];
    conn.read_exact(&mut buf)
        .await
        .with_context(|| "Failed to read auth")?;
    bincode::deserialize(&buf).with_context(|| "Failed to deserialize auth")
}

pub async fn read_ack<T: AsyncRead + AsyncWrite + Unpin>(conn: &mut T) -> Result<Ack> {
    let mut bytes = vec![0u8; PACKET_LEN.ack];
    conn.read_exact(&mut bytes)
        .await
        .with_context(|| "Failed to read ack")?;
    bincode::deserialize(&bytes).with_context(|| "Failed to deserialize ack")
}

pub async fn read_control_cmd<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut T,
) -> Result<ControlChannelCmd> {
    let mut bytes = vec![0u8; PACKET_LEN.c_cmd];
    conn.read_exact(&mut bytes)
        .await
        .with_context(|| "Failed to read cmd")?;
    bincode::deserialize(&bytes).with_context(|| "Failed to deserialize control cmd")
}

pub async fn read_data_cmd<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut T,
) -> Result<DataChannelCmd> {
    let mut bytes = vec![0u8; PACKET_LEN.d_cmd];
    conn.read_exact(&mut bytes)
        .await
        .with_context(|| "Failed to read cmd")?;
    bincode::deserialize(&bytes).with_context(|| "Failed to deserialize data cmd")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The wire format must stay byte-for-byte identical to rathole 0.5.0
    // (protocol v1), so that conduit and rathole peers can talk to each other.

    #[test]
    fn test_packet_lengths() {
        assert_eq!(PACKET_LEN.hello, 4 + 1 + HASH_WIDTH_IN_BYTES);
        assert_eq!(PACKET_LEN.auth, HASH_WIDTH_IN_BYTES);
        assert_eq!(PACKET_LEN.ack, 4);
        assert_eq!(PACKET_LEN.c_cmd, 4);
        assert_eq!(PACKET_LEN.d_cmd, 4);
    }

    #[test]
    fn test_wire_format() {
        let d = [7u8; HASH_WIDTH_IN_BYTES];

        let mut expected = vec![0, 0, 0, 0, 1];
        expected.extend_from_slice(&d);
        assert_eq!(
            bincode::serialize(&Hello::ControlChannelHello(CURRENT_PROTO_VERSION, d)).unwrap(),
            expected
        );

        let mut expected = vec![1, 0, 0, 0, 1];
        expected.extend_from_slice(&d);
        assert_eq!(
            bincode::serialize(&Hello::DataChannelHello(CURRENT_PROTO_VERSION, d)).unwrap(),
            expected
        );

        assert_eq!(bincode::serialize(&Auth(d)).unwrap(), d.to_vec());

        assert_eq!(bincode::serialize(&Ack::Ok).unwrap(), [0, 0, 0, 0]);
        assert_eq!(
            bincode::serialize(&Ack::ServiceNotExist).unwrap(),
            [1, 0, 0, 0]
        );
        assert_eq!(bincode::serialize(&Ack::AuthFailed).unwrap(), [2, 0, 0, 0]);

        assert_eq!(
            bincode::serialize(&ControlChannelCmd::CreateDataChannel).unwrap(),
            [0, 0, 0, 0]
        );
        assert_eq!(
            bincode::serialize(&ControlChannelCmd::HeartBeat).unwrap(),
            [1, 0, 0, 0]
        );
        assert_eq!(
            bincode::serialize(&DataChannelCmd::StartForwardTcp).unwrap(),
            [0, 0, 0, 0]
        );
        assert_eq!(
            bincode::serialize(&DataChannelCmd::StartForwardUdp).unwrap(),
            [1, 0, 0, 0]
        );
    }

    #[test]
    fn test_digest() {
        assert_eq!(
            hex::encode(digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn test_udp_traffic_roundtrip() {
        for from in ["127.0.0.1:5353", "[::1]:5353"] {
            let from: SocketAddr = from.parse().unwrap();
            let t = UdpTraffic {
                from,
                data: Bytes::from_static(b"hello"),
            };

            let mut wire = Vec::new();
            t.write(&mut wire).await.unwrap();

            let mut wire2 = Vec::new();
            UdpTraffic::write_slice(&mut wire2, from, b"hello")
                .await
                .unwrap();
            assert_eq!(wire, wire2);

            // u8 header length, then the header, then the payload
            let hdr_len = wire[0];
            assert_eq!(hdr_len, if from.is_ipv4() { 12 } else { 24 });
            assert_eq!(wire.len(), 1 + hdr_len as usize + 5);

            let mut rd = &wire[1..];
            let got = UdpTraffic::read(&mut rd, hdr_len).await.unwrap();
            assert_eq!(got.from, from);
            assert_eq!(&got.data[..], b"hello");
        }
    }

    #[test]
    fn test_udp_header_wire_format() {
        let hdr = UdpHeader {
            from: "1.2.3.4:258".parse().unwrap(),
            len: 5,
        };
        assert_eq!(
            bincode::serialize(&hdr).unwrap(),
            [0, 0, 0, 0, 1, 2, 3, 4, 2, 1, 5, 0]
        );
    }
}
