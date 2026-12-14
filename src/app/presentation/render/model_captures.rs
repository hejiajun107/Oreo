// Retain admitted sprite pieces only. Surface edits, transient pose pages and
// per-frame side tables do not outlive their source draw plan.
use super::{ObjectDraw, ObjectPieceInstance, ObjectTexture, PlannedObjects};
use crate::app::presentation::frame::ModelFrame;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Captures {
    entries: BTreeMap<(u64, i32), Entry>,
}

struct Entry {
    frame: ModelFrame,
    image: Option<(ObjectDraw, Vec<ObjectPieceInstance>)>,
    active: bool,
}

impl Captures {
    pub(crate) fn begin(&mut self) {
        for entry in self.entries.values_mut() {
            entry.active = false;
        }
    }

    pub(crate) fn request(&mut self, id: u64, frame: ModelFrame) {
        let entry = self
            .entries
            .entry((id, frame.capture))
            .or_insert_with(|| Entry {
                frame,
                image: None,
                active: true,
            });
        entry.active = true;
        entry.frame = frame;
    }

    pub(crate) fn finish(&mut self) {
        self.entries.retain(|_, entry| entry.active);
    }

    pub(crate) fn draw(&mut self, plan: &mut PlannedObjects) {
        if self.entries.is_empty() {
            return;
        }
        for object in &plan.objects {
            let id = object.parent.id;
            for (_, entry) in self.entries.range_mut((id, 0)..=(id, i32::MAX)) {
                if entry.image.is_some() {
                    continue;
                }
                let pieces = plan.pieces(object);
                if pieces.is_empty()
                    || pieces.len() > 128
                    || !pieces.iter().all(|p| {
                        matches!(
                            p.target,
                            ObjectTexture::UnitAtlasPage(_) | ObjectTexture::ShpPage(_)
                        )
                    })
                {
                    continue;
                }
                entry.image = Some((object.parent, pieces.to_vec()));
                if std::env::var_os("VIOLET_LAYER_CHECK").is_some() {
                    eprintln!("OreoCapture {id} {}", pieces.len());
                }
            }
        }
        let mut next = u64::MAX;
        for entry in self.entries.values() {
            let Some((parent, original)) = &entry.image else {
                continue;
            };
            let mut parent = *parent;
            while plan.objects.iter().any(|o| o.parent.id == next) {
                next -= 1;
            }
            parent.id = next;
            next -= 1;
            let mut pieces = original.clone();
            let first = &pieces[0].instance;
            let pivot = [
                first.position[0] + first.size[0] * 0.5,
                first.position[1] + first.size[1] * 0.5,
            ];
            crate::app::presentation::instances::model_frame::apply(
                entry.frame,
                pivot,
                &mut pieces,
                |p| &mut p.instance,
            );
            if !pieces.is_empty() {
                plan.object(parent, pieces);
            }
        }
    }
}
