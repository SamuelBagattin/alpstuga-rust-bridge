//! Wiznet W5500 driver.
//!
//! alpstuga-bridge: upstream also supports the W5100S, W6100 and W6300; this vendored
//! copy keeps the W5500 only (see PATCHES.md).
mod w5500;
pub use w5500::W5500;

use embedded_hal_async::spi::SpiDevice;

pub(crate) trait SealedChip {
    type Address;

    /// The version of the chip as reported by the VERSIONR register.
    /// This is used to verify that the chip is supported by the driver,
    /// and that SPI communication is working.
    const CHIP_VERSION: u8;

    const COMMON_MODE: Self::Address;
    const COMMON_MAC: Self::Address;
    const COMMON_SOCKET_INTR: Self::Address;
    const COMMON_PHY_CFG: Self::Address;
    const COMMON_VERSION: Self::Address;

    const SOCKET_MODE: Self::Address;
    const SOCKET_COMMAND: Self::Address;
    const SOCKET_RXBUF_SIZE: Self::Address;
    const SOCKET_TXBUF_SIZE: Self::Address;
    const SOCKET_TX_FREE_SIZE: Self::Address;
    const SOCKET_TX_DATA_WRITE_PTR: Self::Address;
    const SOCKET_RECVD_SIZE: Self::Address;
    const SOCKET_RX_DATA_READ_PTR: Self::Address;
    const SOCKET_INTR_MASK: Self::Address;
    const SOCKET_INTR: Self::Address;
    const SOCKET_INTR_CLR: Self::Address;

    /// `PHYCFGR` value that holds the PHY in reset with its mode set by the register to
    /// "all capable, auto-negotiation" (alpstuga-bridge addition).
    const PHY_CFG_AUTONEG_IN_RESET: u8;
    /// The same value with the PHY out of reset.
    const PHY_CFG_AUTONEG_RUN: u8;

    /// Socket 0 mode for MACRAW, without the MAC filter bit.
    const SOCKET_MODE_VALUE: u8;
    /// The MAC filter bit of the socket mode register (`MFEN`).
    const SOCKET_MODE_MAC_FILTER: u8;

    const BUF_SIZE: u16;
    const AUTO_WRAP: bool;

    fn rx_addr(addr: u16) -> Self::Address;
    fn tx_addr(addr: u16) -> Self::Address;

    async fn bus_read<SPI: SpiDevice>(spi: &mut SPI, address: Self::Address, data: &mut [u8])
    -> Result<(), SPI::Error>;
    async fn bus_write<SPI: SpiDevice>(spi: &mut SPI, address: Self::Address, data: &[u8]) -> Result<(), SPI::Error>;

    /// Sets the TX/RX buffer sizes of every socket but socket 0 to zero, so socket 0
    /// alone owns the chip's buffer memory (alpstuga-bridge addition).
    async fn release_other_sockets<SPI: SpiDevice>(spi: &mut SPI) -> Result<(), SPI::Error>;
}

/// Trait for Wiznet chips.
#[allow(private_bounds)]
pub trait Chip: SealedChip {}
