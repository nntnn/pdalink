use std::io;
use std::time::Duration;

use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError};
use nusb::{Device, DeviceInfo, Endpoint};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::time::{Instant, sleep, timeout};

use super::wire::{TRANSFER_SIZE, invalid, read_raw};

const SAMSUNG: u16 = 0x04e8;
const GOOGLE: u16 = 0x18d1;
const CONTROL_TIMEOUT: Duration = Duration::from_millis(700);
const REENUMERATION_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Link {
    input: Endpoint<Bulk, In>,
    output: Endpoint<Bulk, Out>,
}

impl Link {
    pub async fn attach() -> io::Result<Option<Self>> {
        let devices: Vec<_> = nusb::list_devices().await?.collect();
        let accessories = devices.iter().filter(|device| is_accessory(device));
        let accessory = match only_device(accessories)? {
            Some(accessory) => accessory.clone(),
            None => {
                let candidates = devices
                    .iter()
                    .filter(|device| device.vendor_id() == SAMSUNG);
                let Some(phone) = only_device(candidates)? else {
                    return Ok(None);
                };
                let bus = phone.bus_id();
                let ports = phone.port_chain();
                enter_accessory(phone.open().await?).await?;

                let deadline = Instant::now() + REENUMERATION_TIMEOUT;
                loop {
                    sleep(Duration::from_millis(150)).await;
                    if let Some(device) = nusb::list_devices().await?.find(|device| {
                        is_accessory(device)
                            && device.bus_id() == bus
                            && device.port_chain() == ports
                    }) {
                        break device;
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "AOA device did not re-enumerate on its original USB port",
                        ));
                    }
                }
            }
        };
        let device = accessory.open().await?;
        let input_address;
        let output_address;
        {
            // Keep the device's live configuration and claim only interface 0. In
            // 2d01 mode interface 1 remains available to the ADB server.
            let config = device
                .active_configuration()
                .map_err(|_| invalid("AOA USB configuration unavailable"))?;
            let interface = config
                .interface_alt_settings()
                .find(|interface| {
                    interface.interface_number() == 0 && interface.alternate_setting() == 0
                })
                .ok_or_else(|| invalid("AOA USB data interface unavailable"))?;
            let bulk = || {
                interface
                    .endpoints()
                    .filter(|ep| ep.transfer_type() == nusb::descriptors::TransferType::Bulk)
            };
            input_address = bulk()
                .find(|ep| ep.direction() == nusb::transfer::Direction::In)
                .ok_or_else(|| invalid("AOA USB input endpoint unavailable"))?
                .address();
            output_address = bulk()
                .find(|ep| ep.direction() == nusb::transfer::Direction::Out)
                .ok_or_else(|| invalid("AOA USB output endpoint unavailable"))?
                .address();
        }
        let interface = device.claim_interface(0).await?;
        Ok(Some(Self {
            input: interface.endpoint::<Bulk, In>(input_address)?,
            output: interface.endpoint::<Bulk, Out>(output_address)?,
        }))
    }

    pub async fn pump(self, stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<()> {
        let (mut outbound, mut inbound) = tokio::io::split(stream);
        let Self { mut input, output } = self;
        let mut output = output.writer(TRANSFER_SIZE);
        let read = async {
            let mut buffer = input.allocate(TRANSFER_SIZE);
            loop {
                input.submit(buffer);
                buffer = input.next_complete().await.into_result()?;
                inbound.write_all(&buffer).await?;
                buffer.clear();
            }
        };
        let write = async {
            loop {
                let raw = read_raw(&mut outbound).await?;
                timeout(WRITE_TIMEOUT, async {
                    output.write_all(&raw).await?;
                    // Android's accessory read submits a 16 KiB USB request.
                    // A transfer ending on a full packet needs a USB ZLP.
                    if raw.len() == TRANSFER_SIZE {
                        output.flush().await?;
                    } else {
                        output.flush_end_async().await?;
                    }
                    Ok::<_, io::Error>(())
                })
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "AOA USB write timed out")
                })??;
            }
        };
        tokio::select! {
            result = read => result,
            result = write => result,
        }
    }
}

fn is_accessory(device: &DeviceInfo) -> bool {
    device.vendor_id() == GOOGLE && matches!(device.product_id(), 0x2d00 | 0x2d01)
}

fn only_device<'a>(
    mut devices: impl Iterator<Item = &'a DeviceInfo>,
) -> io::Result<Option<&'a DeviceInfo>> {
    let device = devices.next();
    if devices.next().is_some() {
        return Err(invalid(
            "Multiple AOA USB candidates; connect only one phone",
        ));
    }
    Ok(device)
}

async fn enter_accessory(device: Device) -> io::Result<()> {
    let version = device
        .control_in(
            ControlIn {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: 51,
                value: 0,
                index: 0,
                length: 2,
            },
            CONTROL_TIMEOUT,
        )
        .await?;
    match &version[..] {
        [low, high] if u16::from_le_bytes([*low, *high]) >= 1 => {}
        _ => return Err(invalid("USB device does not report AOA support")),
    }
    let strings: [&[u8]; 6] = [
        b"PdaLink\0",
        b"PdaLink USB\0",
        b"PdaLink product USB transport\0",
        b"1\0",
        b"https://github.com/nntnn/pdalink\0",
        b"pdalink-rust\0",
    ];
    for (index, value) in strings.into_iter().enumerate() {
        device
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request: 52,
                    value: 0,
                    index: index as u16,
                    data: value,
                },
                CONTROL_TIMEOUT,
            )
            .await?;
    }
    let start = device
        .control_out(
            ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: 53,
                value: 0,
                index: 0,
                data: &[],
            },
            CONTROL_TIMEOUT,
        )
        .await;
    // Re-enumeration may have disconnected the old device before completion.
    match start {
        Ok(()) | Err(TransferError::Disconnected) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
