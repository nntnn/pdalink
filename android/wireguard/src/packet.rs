use crate::MTU;
use smoltcp::{
    phy::ChecksumCapabilities,
    wire::{
        Icmpv4DstUnreachable, Icmpv4Packet, Icmpv4Repr, Icmpv6DstUnreachable, Icmpv6Packet,
        Icmpv6Repr, IpProtocol, IpRepr, Ipv4Packet, Ipv4Repr, Ipv6Packet, Ipv6Repr, TcpControl,
        TcpPacket, TcpRepr, UdpPacket, UdpRepr,
    },
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub fn peer_ip(suffix: u8, ipv6: bool) -> IpAddr {
    if ipv6 {
        Ipv6Addr::new(0xfd66, 0x7064, 0x616c, 0x696e, 0, 0, 0, u16::from(suffix)).into()
    } else {
        Ipv4Addr::new(10, 66, 0, suffix).into()
    }
}

#[derive(Clone)]
pub struct IpFrame<'a> {
    pub header: IpRepr,
    pub payload: &'a [u8],
}

impl<'a> IpFrame<'a> {
    pub fn parse(raw: &'a [u8]) -> Option<Self> {
        if raw.len() > MTU {
            return None;
        }
        match raw.first()? >> 4 {
            4 => {
                let packet = Ipv4Packet::new_checked(raw).ok()?;
                if packet.more_frags() || packet.frag_offset() != 0 {
                    return None;
                }
                Some(Self {
                    header: IpRepr::Ipv4(
                        Ipv4Repr::parse(&packet, &ChecksumCapabilities::default()).ok()?,
                    ),
                    payload: packet.payload(),
                })
            }
            6 => {
                let packet = Ipv6Packet::new_checked(raw).ok()?;
                Some(Self {
                    header: IpRepr::Ipv6(Ipv6Repr::parse(&packet).ok()?),
                    payload: packet.payload(),
                })
            }
            _ => None,
        }
    }

    pub fn tcp(&self) -> Option<(SocketAddr, SocketAddr, TcpControl)> {
        let tcp = TcpPacket::new_checked(self.payload).ok()?;
        let src = self.header.src_addr();
        let dst = self.header.dst_addr();
        let header = TcpRepr::parse(&tcp, &src, &dst, &ChecksumCapabilities::default()).ok()?;
        if header.src_port == 0 || header.dst_port == 0 {
            return None;
        }
        Some((
            SocketAddr::new(src.into(), header.src_port),
            SocketAddr::new(dst.into(), header.dst_port),
            if header.control == TcpControl::Syn && header.ack_number.is_some() {
                TcpControl::None
            } else {
                header.control
            },
        ))
    }

    pub fn udp(&self) -> Option<(SocketAddr, SocketAddr, &'a [u8])> {
        let udp = UdpPacket::new_checked(self.payload).ok()?;
        let src = self.header.src_addr();
        let dst = self.header.dst_addr();
        let header = UdpRepr::parse(&udp, &src, &dst, &ChecksumCapabilities::default()).ok()?;
        if header.src_port == 0 {
            return None;
        }
        Some((
            SocketAddr::new(src.into(), header.src_port),
            SocketAddr::new(dst.into(), header.dst_port),
            udp.payload(),
        ))
    }

    pub fn unreachable(self) -> Vec<u8> {
        unreachable(self.header, self.payload)
    }
}

pub fn udp_payload_limit(ipv6: bool) -> usize {
    MTU - if ipv6 { 48 } else { 28 }
}

pub fn udp_packet(src: SocketAddr, dst: SocketAddr, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > udp_payload_limit(src.is_ipv6()) {
        return None;
    }
    let checksum = ChecksumCapabilities::default();
    let src_ip = src.ip().into();
    let dst_ip = dst.ip().into();
    let udp = UdpRepr {
        src_port: src.port(),
        dst_port: dst.port(),
    };
    let ip = IpRepr::new(
        src_ip,
        dst_ip,
        IpProtocol::Udp,
        udp.header_len() + payload.len(),
        64,
    );
    let mut output = vec![0; ip.header_len() + ip.payload_len()];
    ip.emit(&mut output, &checksum);
    udp.emit(
        &mut UdpPacket::new_unchecked(&mut output[ip.header_len()..]),
        &src_ip,
        &dst_ip,
        payload.len(),
        |buffer| buffer.copy_from_slice(payload),
        &checksum,
    );
    Some(output)
}

pub fn unreachable(header: IpRepr, payload: &[u8]) -> Vec<u8> {
    let checksum = ChecksumCapabilities::default();
    match header {
        IpRepr::Ipv4(original) => {
            let icmp = Icmpv4Repr::DstUnreachable {
                reason: Icmpv4DstUnreachable::PortUnreachable,
                header: original,
                data: &payload[..payload.len().min(8)],
            };
            let ip = IpRepr::new(
                header.dst_addr(),
                header.src_addr(),
                IpProtocol::Icmp,
                icmp.buffer_len(),
                64,
            );
            let mut output = vec![0; ip.header_len() + ip.payload_len()];
            ip.emit(&mut output, &checksum);
            icmp.emit(
                &mut Icmpv4Packet::new_unchecked(&mut output[ip.header_len()..]),
                &checksum,
            );
            output
        }
        IpRepr::Ipv6(original) => {
            let icmp = Icmpv6Repr::DstUnreachable {
                reason: Icmpv6DstUnreachable::PortUnreachable,
                header: original,
                data: &payload[..payload.len().min(MTU - 88)],
            };
            let ip = IpRepr::new(
                header.dst_addr(),
                header.src_addr(),
                IpProtocol::Icmpv6,
                icmp.buffer_len(),
                64,
            );
            let mut output = vec![0; ip.header_len() + ip.payload_len()];
            ip.emit(&mut output, &checksum);
            icmp.emit(
                &original.dst_addr,
                &original.src_addr,
                &mut Icmpv6Packet::new_unchecked(&mut output[ip.header_len()..]),
                &checksum,
            );
            output
        }
    }
}
