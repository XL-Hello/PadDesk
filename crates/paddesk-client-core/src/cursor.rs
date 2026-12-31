use std::{collections::VecDeque, sync::Arc};

use anyhow::{ensure, Result};
use paddesk_protocol::{CursorMove, CursorShapeUpdate};

#[derive(Debug)]
pub struct CursorShape {
    pub id: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot: (u16, u16),
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct CursorSnapshot {
    pub movement: Option<CursorMove>,
    pub shape: Option<Arc<CursorShape>>,
}

#[derive(Default)]
pub struct CursorCache {
    shapes: VecDeque<Arc<CursorShape>>,
    movement: Option<CursorMove>,
}

impl CursorCache {
    pub fn insert(&mut self, shape: CursorShapeUpdate<'_>) -> Result<()> {
        let (width, height) = (shape.width, shape.height);
        ensure!(
            (1..=512).contains(&width) && (1..=512).contains(&height),
            "invalid cursor dimensions"
        );
        let len = usize::from(width) * usize::from(height) * 4;
        let rgba = lz4_flex::block::decompress(shape.pixel_bytes, len)?;
        ensure!(rgba.len() == len, "invalid cursor pixel length");
        self.shapes
            .retain(|old| old.id as u32 != shape.shape_id as u32);
        self.shapes.push_front(Arc::new(CursorShape {
            id: shape.shape_id,
            width,
            height,
            hotspot: (shape.hotspot_x, shape.hotspot_y),
            rgba,
        }));
        self.shapes.truncate(32);
        Ok(())
    }

    pub fn move_to(&mut self, movement: CursorMove) -> bool {
        if self
            .movement
            .is_some_and(|old| !CursorMove::is_newer_seq(movement.seq, old.seq))
        {
            return false;
        }
        self.movement = Some(movement);
        if let Some(index) = self
            .shapes
            .iter()
            .position(|shape| shape.id as u32 == movement.shape_id_low32)
        {
            let shape = self.shapes.remove(index).unwrap();
            self.shapes.push_front(shape);
        }
        true
    }

    pub fn snapshot(&self) -> CursorSnapshot {
        let shape = self
            .movement
            .and_then(|movement| {
                self.shapes
                    .iter()
                    .find(|shape| shape.id as u32 == movement.shape_id_low32)
            })
            .cloned();
        CursorSnapshot {
            movement: self.movement,
            shape,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movement(seq: u16, id: u32) -> CursorMove {
        CursorMove {
            seq,
            shape_id_low32: id,
            x_norm: 0,
            y_norm: 0,
            visible: 1,
            flags: 0,
        }
    }

    #[test]
    fn lru_preserves_recently_used_shape() {
        let mut cache = CursorCache::default();
        let data = lz4_flex::block::compress(&[0; 4]);
        for id in 0..32 {
            cache
                .insert(CursorShapeUpdate {
                    shape_id: id,
                    width: 1,
                    height: 1,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    pixel_fmt: CursorShapeUpdate::RGBA32_LZ4,
                    pixel_bytes: &data,
                })
                .unwrap();
        }
        cache.move_to(movement(1, 0));
        cache
            .insert(CursorShapeUpdate {
                shape_id: 32,
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                pixel_fmt: CursorShapeUpdate::RGBA32_LZ4,
                pixel_bytes: &data,
            })
            .unwrap();
        assert_eq!(cache.snapshot().shape.unwrap().id, 0);
        cache.move_to(movement(2, 1));
        assert!(cache.snapshot().shape.is_none());
    }

    #[test]
    fn ignores_duplicate_and_out_of_order_moves_across_wrap() {
        let mut cache = CursorCache::default();
        assert!(cache.move_to(movement(u16::MAX, 1)));
        assert!(cache.move_to(movement(0, 2)));
        assert!(!cache.move_to(movement(u16::MAX, 1)));
        assert!(!cache.move_to(movement(0, 3)));
        assert_eq!(cache.snapshot().movement.unwrap().shape_id_low32, 2);
    }
}
