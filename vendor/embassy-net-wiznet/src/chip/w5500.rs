use embedded_hal_async::spi::{Operation, SpiDevice};

#[repr(u8)]
pub enum RegisterBlock {
    Common = 0x00,
    Socket0 = 0x01,
    TxBuf = 0x02,
    RxBuf = 0x03,
}

/// Wiznet W5500 chip.
pub enum W5500 {}

impl super::Chip for W5500 {}
impl super::SealedChip for W5500 {
    type Address = (RegisterBlock, u16);

    const CHIP_VERSION: u8 = 0x04;

    const COMMON_MODE: Self::Address = (RegisterBlock::Common, 0x00);
    const COMMON_MAC: Self::Address = (RegisterBlock::Common, 0x09);
    const COMMON_SOCKET_INTR: Self::Address = (RegisterBlock::Common, 0x18);
    const COMMON_PHY_CFG: Self::Address = (RegisterBlock::Common, 0x2E);
    const COMMON_VERSION: Self::Address = (RegisterBlock::Common, 0x39);

    const SOCKET_MODE: Self::Address = (RegisterBlock::Socket0, 0x00);
    const SOCKET_COMMAND: Self::Address = (RegisterBlock::Socket0, 0x01);
    const SOCKET_RXBUF_SIZE: Self::Address = (RegisterBlock::Socket0, 0x1E);
    const SOCKET_TXBUF_SIZE: Self::Address = (RegisterBlock::Socket0, 0x1F);
    const SOCKET_TX_FREE_SIZE: Self::Address = (RegisterBlock::Socket0, 0x20);
    const SOCKET_TX_DATA_WRITE_PTR: Self::Address = (RegisterBlock::Socket0, 0x24);
    const SOCKET_RECVD_SIZE: Self::Address = (RegisterBlock::Socket0, 0x26);
    const SOCKET_RX_DATA_READ_PTR: Self::Address = (RegisterBlock::Socket0, 0x28);
    const SOCKET_INTR_MASK: Self::Address = (RegisterBlock::Socket0, 0x2C);
    const SOCKET_INTR: Self::Address = (RegisterBlock::Socket0, 0x02);
    const SOCKET_INTR_CLR: Self::Address = (RegisterBlock::Socket0, 0x02);

    // PHYCFGR (datasheet v1.1.0, p. 39): bit 7 RST (0 = reset), bit 6 OPMD (1 = mode
    // from OPMDC, 0 = from the PMODE pins), bits 5..3 OPMDC (111 = all capable,
    // auto-negotiation). Same sequence as Espressif's esp-eth-drivers W5500 PHY driver.
    const PHY_CFG_AUTONEG_IN_RESET: u8 = 0b0111_1000;
    const PHY_CFG_AUTONEG_RUN: u8 = 0b1111_1000;

    // Sn_MR (datasheet v1.1.0, p. 44): P[3:0] = 0b0100 is MACRAW; bit 7 is MFEN.
    // Upstream writes both bits; the filter is now chosen at `new()` (PATCHES.md).
    const SOCKET_MODE_VALUE: u8 = 1 << 2;
    const SOCKET_MODE_MAC_FILTER: u8 = 1 << 7;

    const BUF_SIZE: u16 = 0x4000;
    const AUTO_WRAP: bool = true;

    fn rx_addr(addr: u16) -> Self::Address {
        (RegisterBlock::RxBuf, addr)
    }

    fn tx_addr(addr: u16) -> Self::Address {
        (RegisterBlock::TxBuf, addr)
    }

    async fn bus_read<SPI: SpiDevice>(
        spi: &mut SPI,
        address: Self::Address,
        data: &mut [u8],
    ) -> Result<(), SPI::Error> {
        // One write for the 3-byte header (upstream d58a5410, #5707).
        let addr = address.1.to_be_bytes();
        let header = [addr[0], addr[1], (address.0 as u8) << 3];
        let operations = &mut [Operation::Write(&header), Operation::TransferInPlace(data)];
        spi.transaction(operations).await
    }

    async fn bus_write<SPI: SpiDevice>(spi: &mut SPI, address: Self::Address, data: &[u8]) -> Result<(), SPI::Error> {
        let addr = address.1.to_be_bytes();
        let header = [addr[0], addr[1], (address.0 as u8) << 3 | 0b0000_0100];
        let operations = &mut [Operation::Write(&header), Operation::Write(data)];
        spi.transaction(operations).await
    }

    async fn release_other_sockets<SPI: SpiDevice>(spi: &mut SPI) -> Result<(), SPI::Error> {
        // Socket n's register block is BSB = 4n + 1; Sn_RXBUF_SIZE (0x1E) and
        // Sn_TXBUF_SIZE (0x1F) are adjacent, so one 2-byte write per socket.
        for n in 1u8..8 {
            let header = [0x00, 0x1E, ((4 * n + 1) << 3) | 0b0000_0100];
            spi.transaction(&mut [Operation::Write(&header), Operation::Write(&[0, 0])]).await?;
        }
        Ok(())
    }
}
