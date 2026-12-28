use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Mutex;

use crate::devices::MmioDevice;
use crate::hv;

// PL011 register offsets
const UARTDR: u64 = 0x000;
const UARTRSR: u64 = 0x004;
const UARTFR: u64 = 0x018;
const UARTILPR: u64 = 0x020;
const UARTIBRD: u64 = 0x024;
const UARTFBRD: u64 = 0x028;
const UARTLCR_H: u64 = 0x02c;
const UARTCR: u64 = 0x030;
const UARTIFLS: u64 = 0x034;
const UARTIMSC: u64 = 0x038;
const UARTRIS: u64 = 0x03c;
const UARTMIS: u64 = 0x040;
const UARTICR: u64 = 0x044;
const UARTDMACR: u64 = 0x048;

const FR_RXFE: u32 = 1 << 4;
const FR_TXFE: u32 = 1 << 7;

const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;

const PRIMECELL_ID: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

struct Pl011State {
    rx_fifo: VecDeque<u8>,
    tx_line: Vec<u8>,
    cr: u32,
    lcr_h: u32,
    ibrd: u32,
    fbrd: u32,
    ifls: u32,
    imsc: u32,
    ris: u32,
    ilpr: u32,
    dmacr: u32,
    irq_asserted: bool,
}

pub struct Pl011 {
    spi_intid: u32,
    state: Mutex<Pl011State>,
}

impl Pl011 {
    pub fn new(spi_intid: u32) -> Self {
        Self {
            spi_intid,
            state: Mutex::new(Pl011State {
                rx_fifo: VecDeque::new(),
                tx_line: Vec::with_capacity(256),
                cr: 0x0300, // TXE | RXE
                lcr_h: 0,
                ibrd: 0,
                fbrd: 0,
                ifls: 0x12,
                imsc: 0,
                ris: 0,
                ilpr: 0,
                dmacr: 0,
                irq_asserted: false,
            }),
        }
    }

    #[allow(dead_code)]
    pub fn push_input(&self, bytes: &[u8]) {
        let mut s = self.state.lock().unwrap();
        s.rx_fifo.extend(bytes);
        if !s.rx_fifo.is_empty() {
            s.ris |= INT_RX;
            self.update_irq(&mut s);
        }
    }

    fn update_irq(&self, s: &mut Pl011State) {
        let level = (s.ris & s.imsc) != 0;
        if level != s.irq_asserted {
            s.irq_asserted = level;
            let _ = hv::gic_set_spi(self.spi_intid, level);
        }
    }
}

impl MmioDevice for Pl011 {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        let mut s = self.state.lock().unwrap();
        let val = match offset {
            UARTDR => {
                let b = s.rx_fifo.pop_front().unwrap_or(0) as u32;
                if s.rx_fifo.is_empty() {
                    s.ris &= !INT_RX;
                    self.update_irq(&mut s);
                }
                b
            }
            UARTRSR => 0,
            UARTFR => {
                let mut fr = FR_TXFE;
                if s.rx_fifo.is_empty() {
                    fr |= FR_RXFE;
                }
                fr
            }
            UARTILPR => s.ilpr,
            UARTIBRD => s.ibrd,
            UARTFBRD => s.fbrd,
            UARTLCR_H => s.lcr_h,
            UARTCR => s.cr,
            UARTIFLS => s.ifls,
            UARTIMSC => s.imsc,
            UARTRIS => s.ris,
            UARTMIS => s.ris & s.imsc,
            UARTDMACR => s.dmacr,
            0xfe0..=0xffc if (offset & 3) == 0 => {
                let idx = ((offset - 0xfe0) >> 2) as usize;
                PRIMECELL_ID[idx]
            }
            _ => 0,
        };
        val as u64
    }

    fn write(&self, offset: u64, _size: usize, val: u64) {
        let v = val as u32;
        let mut s = self.state.lock().unwrap();
        match offset {
            UARTDR => {
                let ch = (v & 0xff) as u8;
                s.tx_line.push(ch);
                if ch == b'\n' || s.tx_line.len() >= 128 {
                    let mut out = io::stdout().lock();
                    let _ = out.write_all(&s.tx_line);
                    let _ = out.flush();
                    s.tx_line.clear();
                }
                s.ris |= INT_TX;
                self.update_irq(&mut s);
            }
            UARTILPR => s.ilpr = v,
            UARTIBRD => s.ibrd = v,
            UARTFBRD => s.fbrd = v,
            UARTLCR_H => s.lcr_h = v,
            UARTCR => s.cr = v,
            UARTIFLS => s.ifls = v,
            UARTIMSC => {
                s.imsc = v;
                self.update_irq(&mut s);
            }
            UARTICR => {
                s.ris &= !v;
                self.update_irq(&mut s);
            }
            UARTDMACR => s.dmacr = v,
            _ => {}
        }
    }
}
