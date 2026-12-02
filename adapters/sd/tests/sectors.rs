use core::cell::RefCell;
use embedded_sdmmc_types::blockdevice::{Block, BlockCount, BlockDevice, BlockIdx};
use kura_backend::{Access, Backend, Fault, Request, Storage};
use kura_sd::{Error, Sectors};

struct Card {
    blocks: RefCell<[Block; 8]>,
    partial_failure_at: Option<u32>,
}
impl Card {
    fn new(partial_failure_at: Option<u32>) -> Self {
        Self {
            blocks: RefCell::new(std::array::from_fn(|_| Block::new())),
            partial_failure_at,
        }
    }
}
impl BlockDevice for &Card {
    type Error = std::io::Error;
    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        Ok(BlockCount(8))
    }
    fn read(&self, out: &mut [Block], idx: BlockIdx) -> Result<(), Self::Error> {
        let a = idx.0 as usize;
        out.clone_from_slice(&self.blocks.borrow()[a..a + out.len()]);
        Ok(())
    }
    fn write(&self, data: &[Block], idx: BlockIdx) -> Result<(), Self::Error> {
        let a = idx.0 as usize;
        if Some(idx.0) == self.partial_failure_at {
            self.blocks.borrow_mut()[a] = data[0].clone();
            return Err(std::io::Error::other(
                "write interrupted after card accepted a sector",
            ));
        }
        self.blocks.borrow_mut()[a..a + data.len()].clone_from_slice(data);
        Ok(())
    }
}
#[test]
fn negotiated_sector_io_stays_in_owned_region() {
    let card = Card::new(None);
    let mut scratch = [Block::new(), Block::new()];
    let req = Request {
        access: Access::ReadWriteSync,
        max_transfer: 16384,
        latency_ns: None,
    };
    let mut s = Sectors::writable_region(&card, &mut scratch, 2..5).unwrap();
    assert!(matches!(
        Backend::open(&mut s, req, || 0),
        Err(Fault::Unsupported)
    ));
    let mut b = Backend::open(
        s,
        Request {
            access: Access::ReadWrite,
            ..req
        },
        || 0,
    )
    .unwrap();
    assert_eq!(b.extent(), 1536);
    b.write_all_at(0, &[7; 1536]).unwrap();
    let mut data = [0; 1536];
    b.read_exact_at(0, &mut data).unwrap();
    assert_eq!(data, [7; 1536]);
    assert!(matches!(
        b.write_all_at(1536, &[1; 512]).unwrap_err().reason,
        Fault::OutOfRange
    ));
    assert_eq!(card.blocks.borrow()[1].contents, [0; 512]);
    assert_eq!(card.blocks.borrow()[5].contents, [0; 512]);
    let mut ro = Sectors::read_only(&card, &mut scratch).unwrap();
    assert!(matches!(
        ro.write(0, &[0; 512]).unwrap_err().error,
        Error::ReadOnly
    ));
    assert!(Sectors::writable_region(&card, &mut scratch, 7..9).is_err());
}

#[test]
fn ambiguous_block_error_only_confirms_preceding_successful_calls() {
    let card = Card::new(Some(3));
    let mut scratch = [Block::new(), Block::new()];
    let sectors = Sectors::writable_region(&card, &mut scratch, 2..5).unwrap();
    let mut backend = Backend::open(
        sectors,
        Request {
            access: Access::ReadWrite,
            max_transfer: 1024,
            latency_ns: None,
        },
        || 0,
    )
    .unwrap();
    let failure = backend.write_all_at(0, &[1; 1536]).unwrap_err();
    assert_eq!(failure.confirmed, 512);
    assert!(matches!(failure.reason, Fault::Device(Error::Media(_))));
    let blocks = card.blocks.borrow();
    assert_eq!(blocks[2].contents, [1; 512]);
    assert_eq!(blocks[3].contents, [1; 512]);
    assert_eq!(blocks[4].contents, [0; 512]);
}
