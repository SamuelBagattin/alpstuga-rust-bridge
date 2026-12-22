use core::marker::PhantomData;

use embassy_time::{Duration, Instant, Timer};
use embedded_hal_async::spi::SpiDevice;

use crate::chip::Chip;
use crate::{MacFilter, stats};

/// Longest time `write_frame` waits for room in the chip's TX buffer before dropping
/// the frame (alpstuga-bridge: upstream spins forever, see PATCHES.md).
const TX_SPACE_TIMEOUT: Duration = Duration::from_millis(50);
/// Pause between two polls of the TX free size while waiting for room.
const TX_SPACE_POLL: Duration = Duration::from_micros(200);
/// `Sn_RX_RSR` is read until two consecutive reads agree (datasheet); give up after this
/// many reads instead of looping forever on a flaky bus.
const RX_SIZE_MAX_READS: usize = 8;
/// Time the PHY is held in reset (Espressif's driver: 10 ms).
const PHY_RESET_HOLD: Duration = Duration::from_millis(10);
/// Largest Ethernet frame the W5500 hands over in MACRAW mode (no FCS).
const MAX_FRAME: usize = 1514;

#[repr(u8)]
enum Command {
    Open = 0x01,
    Send = 0x20,
    Receive = 0x40,
}

#[repr(u8)]
enum Interrupt {
    Receive = 0b00100_u8,
    SendOk = 0b10000_u8,
}

/// Longest wait for the chip to accept a socket command (`Sn_CR` back to 0) and for a
/// frame to leave (`SEND_OK`): a 1514-byte frame takes 1.2 ms at 10 Mbit/s.
const COMMAND_TIMEOUT: Duration = Duration::from_millis(20);

/// Wiznet chip in MACRAW mode
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub(crate) struct WiznetDevice<C, SPI> {
    spi: SPI,
    _phantom: PhantomData<C>,
}

/// Error type when initializing a new Wiznet device
pub enum InitError<SE> {
    /// Error occurred when sending or receiving SPI data
    SpiError(SE),
    /// The chip returned a version that isn't expected or supported
    InvalidChipVersion {
        /// The version that is supported
        expected: u8,
        /// The version that was returned by the chip
        actual: u8,
    },
}

impl<SE> From<SE> for InitError<SE> {
    fn from(e: SE) -> Self {
        InitError::SpiError(e)
    }
}

impl<SE> core::fmt::Debug for InitError<SE>
where
    SE: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            InitError::SpiError(e) => write!(f, "SpiError({:?})", e),
            InitError::InvalidChipVersion { expected, actual } => {
                write!(f, "InvalidChipVersion {{ expected: {}, actual: {} }}", expected, actual)
            }
        }
    }
}

#[cfg(feature = "defmt")]
impl<SE> defmt::Format for InitError<SE>
where
    SE: defmt::Format,
{
    fn format(&self, f: defmt::Formatter) {
        match self {
            InitError::SpiError(e) => defmt::write!(f, "SpiError({})", e),
            InitError::InvalidChipVersion { expected, actual } => {
                defmt::write!(f, "InvalidChipVersion {{ expected: {}, actual: {} }}", expected, actual)
            }
        }
    }
}

impl<C: Chip, SPI: SpiDevice> WiznetDevice<C, SPI> {
    /// Create and initialize the driver
    pub async fn new(spi: SPI, mac_addr: [u8; 6], filter: MacFilter) -> Result<Self, InitError<SPI::Error>> {
        let mut this = Self {
            spi,
            _phantom: PhantomData,
        };

        // Reset device
        this.bus_write(C::COMMON_MODE, &[0x80]).await?;

        // Check the version of the chip
        let mut version = [0];
        this.bus_read(C::COMMON_VERSION, &mut version).await?;
        if version[0] != C::CHIP_VERSION {
            #[cfg(feature = "defmt")]
            defmt::error!("invalid chip version: {} (expected {})", version[0], C::CHIP_VERSION);
            return Err(InitError::InvalidChipVersion {
                actual: version[0],
                expected: C::CHIP_VERSION,
            });
        }

        // Restart the PHY with auto-negotiation set by register (alpstuga-bridge addition,
        // PATCHES.md): left to its PMODE pins after reset, the W5500 on the Sub-Ethernet
        // board came up at 10 Mbit/s half duplex where Espressif's driver, which does
        // this, gets 100 Mbit/s full duplex on the same port.
        this.bus_write(C::COMMON_PHY_CFG, &[C::PHY_CFG_AUTONEG_IN_RESET]).await?;
        Timer::after(PHY_RESET_HOLD).await;
        this.bus_write(C::COMMON_PHY_CFG, &[C::PHY_CFG_AUTONEG_RUN]).await?;

        // Enable interrupt pin
        this.bus_write(C::COMMON_SOCKET_INTR, &[0x01]).await?;
        // Enable receive interrupt
        this.bus_write(C::SOCKET_INTR_MASK, &[Interrupt::Receive as u8]).await?;

        // Set MAC address
        this.bus_write(C::COMMON_MAC, &mac_addr).await?;

        // Set the raw socket RX/TX buffer sizes.
        let buf_kbs = (C::BUF_SIZE / 1024) as u8;
        this.bus_write(C::SOCKET_TXBUF_SIZE, &[buf_kbs]).await?;
        this.bus_write(C::SOCKET_RXBUF_SIZE, &[buf_kbs]).await?;

        // Give the other sockets' buffers back: the sums of Sn_TXBUF_SIZE and of
        // Sn_RXBUF_SIZE must not exceed 16 KiB (datasheet), and sockets 1-7 default to
        // 2 KiB each (upstream leaves them, 30 KiB in total; alpstuga-bridge addition).
        C::release_other_sockets(&mut this.spi).await?;

        // MACRAW mode, with or without the MAC filter (upstream: always with).
        let mode = match filter {
            MacFilter::Enabled => C::SOCKET_MODE_VALUE | C::SOCKET_MODE_MAC_FILTER,
            MacFilter::Disabled => C::SOCKET_MODE_VALUE,
        };
        this.bus_write(C::SOCKET_MODE, &[mode]).await?;
        this.command(Command::Open).await?;

        Ok(this)
    }

    async fn bus_read(&mut self, address: C::Address, data: &mut [u8]) -> Result<(), SPI::Error> {
        C::bus_read(&mut self.spi, address, data).await
    }

    async fn bus_write(&mut self, address: C::Address, data: &[u8]) -> Result<(), SPI::Error> {
        C::bus_write(&mut self.spi, address, data).await
    }

    async fn reset_interrupt(&mut self, code: Interrupt) -> Result<(), SPI::Error> {
        let data = [code as u8];
        self.bus_write(C::SOCKET_INTR_CLR, &data).await
    }

    async fn get_tx_write_ptr(&mut self) -> Result<u16, SPI::Error> {
        let mut data = [0u8; 2];
        self.bus_read(C::SOCKET_TX_DATA_WRITE_PTR, &mut data).await?;
        Ok(u16::from_be_bytes(data))
    }

    async fn set_tx_write_ptr(&mut self, ptr: u16) -> Result<(), SPI::Error> {
        let data = ptr.to_be_bytes();
        self.bus_write(C::SOCKET_TX_DATA_WRITE_PTR, &data).await
    }

    async fn get_rx_read_ptr(&mut self) -> Result<u16, SPI::Error> {
        let mut data = [0u8; 2];
        self.bus_read(C::SOCKET_RX_DATA_READ_PTR, &mut data).await?;
        Ok(u16::from_be_bytes(data))
    }

    async fn set_rx_read_ptr(&mut self, ptr: u16) -> Result<(), SPI::Error> {
        let data = ptr.to_be_bytes();
        self.bus_write(C::SOCKET_RX_DATA_READ_PTR, &data).await
    }

    /// Issues a socket command and waits (bounded) until the chip has accepted it:
    /// `Sn_CR` clears itself then (datasheet §4.2). Upstream writes the next command
    /// right away, and a command written before the previous one is accepted can be
    /// lost — a SEND lost that way strands its frame (alpstuga-bridge, PATCHES.md).
    async fn command(&mut self, command: Command) -> Result<(), SPI::Error> {
        let data = [command as u8];
        self.bus_write(C::SOCKET_COMMAND, &data).await?;
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        loop {
            let mut cr = [0u8];
            self.bus_read(C::SOCKET_COMMAND, &mut cr).await?;
            if cr[0] == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                stats::count_command_timeout();
                return Ok(());
            }
        }
    }

    /// Waits (bounded) for `SEND_OK` after a SEND, then clears it, as Espressif's
    /// driver does: the next frame is only handed to the chip once this one is out.
    async fn wait_send_ok(&mut self) -> Result<(), SPI::Error> {
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        loop {
            let mut ir = [0u8];
            self.bus_read(C::SOCKET_INTR, &mut ir).await?;
            if ir[0] & Interrupt::SendOk as u8 != 0 {
                return self.reset_interrupt(Interrupt::SendOk).await;
            }
            if Instant::now() >= deadline {
                stats::count_command_timeout();
                return Ok(());
            }
        }
    }

    /// Bytes waiting in the RX buffer, or `None` if the register never read twice the
    /// same (bounded; upstream loops forever).
    async fn get_rx_size(&mut self) -> Result<Option<u16>, SPI::Error> {
        let mut prev = [0u8; 2];
        self.bus_read(C::SOCKET_RECVD_SIZE, &mut prev).await?;
        for _ in 1..RX_SIZE_MAX_READS {
            // Wait until two sequential reads are equal
            let mut cur = [0u8; 2];
            self.bus_read(C::SOCKET_RECVD_SIZE, &mut cur).await?;
            if cur == prev {
                return Ok(Some(u16::from_be_bytes(cur)));
            }
            prev = cur;
        }
        Ok(None)
    }

    async fn get_tx_free_size(&mut self) -> Result<u16, SPI::Error> {
        let mut data = [0; 2];
        self.bus_read(C::SOCKET_TX_FREE_SIZE, &mut data).await?;
        Ok(u16::from_be_bytes(data))
    }

    /// Read bytes from the RX buffer.
    async fn read_bytes(&mut self, read_ptr: &mut u16, buffer: &mut [u8]) -> Result<(), SPI::Error> {
        if C::AUTO_WRAP {
            self.bus_read(C::rx_addr(*read_ptr), buffer).await?;
        } else {
            let addr = *read_ptr % C::BUF_SIZE;
            if addr as usize + buffer.len() <= C::BUF_SIZE as usize {
                self.bus_read(C::rx_addr(addr), buffer).await?;
            } else {
                let n = C::BUF_SIZE - addr;
                self.bus_read(C::rx_addr(addr), &mut buffer[..n as usize]).await?;
                self.bus_read(C::rx_addr(0), &mut buffer[n as usize..]).await?;
            }
        }

        *read_ptr = (*read_ptr).wrapping_add(buffer.len() as u16);

        Ok(())
    }

    /// Read one ethernet frame from the device.
    ///
    /// Returns `Some(len)` when the chip held a frame (more may be waiting: call again);
    /// `len` is 0 if that frame was skipped as oversized. Returns `None` when the RX
    /// buffer is empty or was resynchronised.
    ///
    /// alpstuga-bridge changes (PATCHES.md): the interrupt flag is cleared *before*
    /// the buffer is inspected, so a frame arriving meanwhile raises it again instead
    /// of being stranded; the length header is validated, and a bad one makes the driver
    /// skip everything received so far instead of panicking or reading garbage.
    pub async fn read_frame(&mut self, frame: &mut [u8]) -> Result<Option<usize>, SPI::Error> {
        self.reset_interrupt(Interrupt::Receive).await?;

        let rx_size = match self.get_rx_size().await? {
            Some(0) => return Ok(None),
            Some(n) => n as usize,
            None => {
                stats::count_rx_error();
                return Ok(None);
            }
        };

        let start_ptr = self.get_rx_read_ptr().await?;
        let mut read_ptr = start_ptr;

        // First two bytes give the size of the received ethernet frame, header included.
        let mut frame_bytes = [0u8; 2];
        self.read_bytes(&mut read_ptr, &mut frame_bytes).await?;
        let total = u16::from_be_bytes(frame_bytes) as usize;
        let frame_size = total.wrapping_sub(2);

        if total <= 2 || total > rx_size {
            // Out of sync with the chip (upstream #7818): drop everything it holds now.
            stats::count_rx_error();
            #[cfg(feature = "defmt")]
            defmt::warn!("wiznet: bad RX header {} with {} B pending, resynchronising", total, rx_size);
            self.set_rx_read_ptr(start_ptr.wrapping_add(rx_size as u16)).await?;
            self.command(Command::Receive).await?;
            return Ok(None);
        }
        if frame_size > MAX_FRAME.min(frame.len()) {
            // A consistent header for a frame we cannot hold (e.g. VLAN-tagged): skip
            // exactly this frame (upstream #5706 passes it on truncated instead).
            stats::count_rx_error();
            #[cfg(feature = "defmt")]
            defmt::warn!("wiznet: oversized RX frame of {} B skipped", frame_size);
            self.set_rx_read_ptr(start_ptr.wrapping_add(total as u16)).await?;
            self.command(Command::Receive).await?;
            return Ok(Some(0));
        }

        // Read the ethernet frame
        self.read_bytes(&mut read_ptr, &mut frame[..frame_size]).await?;

        // Register RX as completed
        self.set_rx_read_ptr(read_ptr).await?;
        self.command(Command::Receive).await?;

        stats::count_rx_frame(&frame[..frame_size]);
        #[cfg(feature = "frame-trace")]
        crate::trace::frame("rx", &frame[..frame_size]);
        Ok(Some(frame_size))
    }

    /// Write an ethernet frame to the device. Returns number of bytes written, `0` if
    /// the frame was dropped because the chip had no room for it within
    /// `TX_SPACE_TIMEOUT` (upstream busy-waits forever, starving every other task).
    pub async fn write_frame(&mut self, frame: &[u8]) -> Result<usize, SPI::Error> {
        if frame.len() > MAX_FRAME {
            stats::count_tx_dropped();
            return Ok(0);
        }
        let deadline = Instant::now() + TX_SPACE_TIMEOUT;
        while self.get_tx_free_size().await? < frame.len() as u16 {
            if Instant::now() >= deadline {
                stats::count_tx_dropped();
                return Ok(0);
            }
            Timer::after(TX_SPACE_POLL).await;
        }
        let write_ptr = self.get_tx_write_ptr().await?;

        if C::AUTO_WRAP {
            self.bus_write(C::tx_addr(write_ptr), frame).await?;
        } else {
            let addr = write_ptr % C::BUF_SIZE;
            if addr as usize + frame.len() <= C::BUF_SIZE as usize {
                self.bus_write(C::tx_addr(addr), frame).await?;
            } else {
                let n = C::BUF_SIZE - addr;
                self.bus_write(C::tx_addr(addr), &frame[..n as usize]).await?;
                self.bus_write(C::tx_addr(0), &frame[n as usize..]).await?;
            }
        }

        self.set_tx_write_ptr(write_ptr.wrapping_add(frame.len() as u16))
            .await?;
        self.command(Command::Send).await?;
        self.wait_send_ok().await?;
        stats::count_tx_frame();
        #[cfg(feature = "frame-trace")]
        crate::trace::frame("tx", frame);
        Ok(frame.len())
    }

    /// Reads the PHY configuration register (`PHYCFGR` on the W5500: bit 0 link,
    /// bit 1 100 Mbit/s, bit 2 full duplex). `None` on a bus error.
    pub async fn phy_cfg(&mut self) -> Option<u8> {
        let mut reg = [0];
        self.bus_read(C::COMMON_PHY_CFG, &mut reg).await.ok()?;
        Some(reg[0])
    }
}
