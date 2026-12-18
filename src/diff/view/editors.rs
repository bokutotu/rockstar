use super::*;
use crate::{
    file_buffer::{BufferEvent, FileBuffer},
    file_view::{CommentLine, FileView, JumpList},
};
use gpui_kit::{EntityId, Point, Subscription, Task};
use std::time::Duration;

pub(super) struct Editors {
    pub left: Entity<FileView>,
    pub right: Entity<FileView>,
    scroll: Point<Pixels>,
    _subscriptions: Vec<Subscription>,
    realign: Option<Task<()>>,
}

impl Editors {
    pub(super) fn get(&self, side: Side) -> &Entity<FileView> {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    pub(super) fn stamp(&self, cx: &App) -> (i32, u64) {
        let buffer = self.right.read(cx).buffer.read(cx);
        (buffer.version, buffer.disk_epoch)
    }

    fn align(&self, hunks: &[DiffHunk], cx: &mut App) {
        let [left, right] = DiffRows::pair(
            hunks,
            self.left.read(cx).buffer.read(cx).line_count(),
            self.right.read(cx).buffer.read(cx).line_count(),
            !self.right.read(cx).read_only(),
        );
        for (file, rows) in [(&self.left, left), (&self.right, right)] {
            file.update(cx, |file, cx| {
                file.surface.projection.diff = Some(rows);
                cx.notify();
            });
        }
    }

    fn sync_scroll(&mut self, side: Side, cx: &mut App) {
        let surface = &self.get(side).read(cx).surface;
        let scroll = surface.scroll;
        if scroll == self.scroll {
            return;
        }
        let width = surface.cache.max_seen_width;
        self.scroll = scroll;
        let peer = if side == Side::Left {
            &self.right
        } else {
            &self.left
        };
        peer.update(cx, |file, cx| {
            file.surface.cache.max_seen_width = file.surface.cache.max_seen_width.max(width);
            file.surface.scroll = scroll;
            cx.notify();
        });
    }
}

impl DiffView {
    pub(crate) fn active_editor(&self) -> Option<Entity<FileView>> {
        Some(self.editors.as_ref()?.get(self.active_side.get()?).clone())
    }

    pub(crate) fn forget_buffer(&mut self, id: EntityId, cx: &mut Context<Self>) {
        if self
            .editors
            .as_ref()
            .is_some_and(|e| e.right.read(cx).buffer.entity_id() == id)
        {
            self.editors = None;
            self.document = None;
            self.request += 1;
            self.session
                .update(cx, |session, cx| session.invalidate(cx));
            cx.notify();
        }
    }

    pub(super) fn show_document(
        &mut self,
        document: DiffDocument,
        stamp: Option<(i32, u64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let document = Arc::new(document);
        self.document = Some(document.clone());
        let (Some(before), Some(after)) = (document.before.text(), document.after.text()) else {
            self.editors = None;
            return;
        };
        let entry = self.selected_entry.as_ref().unwrap();
        // Symlink text is the link destination, not the contents of its target.
        let editable = entry.section != DiffSection::Staged
            && matches!(document.after.mode, Some(0o100644 | 0o100755));
        if let Some(editors) = &mut self.editors
            && editable == !editors.right.read(cx).read_only()
        {
            // Refresh snapshots in place, without resetting the cursor, selection,
            // insert session or undo history on every filesystem notification.
            editors.realign = None;
            editors
                .left
                .read(cx)
                .buffer
                .clone()
                .update(cx, |buffer, cx| {
                    buffer.apply_disk_contents(Ok(before), cx);
                });
            if stamp == Some(editors.stamp(cx)) {
                editors
                    .right
                    .read(cx)
                    .buffer
                    .clone()
                    .update(cx, |buffer, cx| {
                        buffer.apply_disk_contents(Ok(after), cx);
                    });
            }
            editors.align(&document.hunks, cx);
        } else {
            let root = &self.session.read(cx).snapshot.root;
            let old_path = root.join(entry.old_path.as_deref().unwrap_or(entry.path()));
            let new_path = root.join(entry.path());
            let left = cx.new(|_| FileBuffer::from_disk_text(old_path, before.to_owned()));
            let right = if editable {
                let Ok(buffer) = self
                    .tab
                    .update(cx, |tab, cx| tab.diff_buffer(new_path, after, window, cx))
                else {
                    return;
                };
                buffer
            } else {
                cx.new(|_| FileBuffer::from_disk_text(new_path, after.to_owned()))
            };
            let rows = DiffRows::pair(
                &document.hunks,
                left.read(cx).line_count(),
                right.read(cx).line_count(),
                editable,
            );
            self.editors = Some(self.create_editors(left, right, rows, window, cx));
            if self.body_focus.contains_focused(window, cx) {
                self.focus_body(window, cx);
            }
        }
        let right = self
            .editors
            .as_ref()
            .unwrap()
            .right
            .read(cx)
            .buffer
            .read(cx);
        if editable && (right.dirty() || right.saved_text() != after) {
            self.realign(cx);
        }
    }

    fn create_editors(
        &self,
        left: Entity<FileBuffer>,
        right: Entity<FileBuffer>,
        [old_rows, new_rows]: [DiffRows; 2],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Editors {
        let mut subscriptions = Vec::new();
        if new_rows.side == crate::diff::DiffSide::Worktree {
            subscriptions.push(cx.subscribe(&right, |this, _, event: &BufferEvent, cx| {
                match event {
                    BufferEvent::TextChanged(_) => this.realign(cx),
                    BufferEvent::Saved(_) => this
                        .session
                        .update(cx, |session, cx| session.invalidate(cx)),
                    BufferEvent::SaveFailed => {}
                }
                cx.notify();
            }));
        }
        let mut editor = |buffer, rows, side| {
            let jumps = cx.new(|_| JumpList::default());
            let file =
                cx.new(|cx| FileView::new(buffer, self.vim.clone(), jumps, Some(rows), window, cx));
            subscriptions.push(cx.subscribe_in(
                &file,
                window,
                move |this, _, line: &CommentLine, window, cx| {
                    this.comment_line(line.0, side, window, cx);
                },
            ));
            subscriptions
                .push(cx.subscribe(&file, |_, _, event: &VimEvent, cx| cx.emit(event.clone())));
            subscriptions.push(
                cx.observe_in(&file, window, move |this, editor, window, cx| {
                    if editor.focus_handle(cx).is_focused(window)
                        && !cx.global::<Mode>().is_overlay()
                    {
                        this.active_side.set(Some(side));
                        let mode = editor.read(cx).mode();
                        if mode != *cx.global::<Mode>() {
                            cx.set_global(mode);
                        }
                    }
                    if let Some(editors) = &mut this.editors {
                        editors.sync_scroll(side, cx);
                    }
                    cx.notify();
                }),
            );
            file
        };
        Editors {
            left: editor(left, old_rows, Side::Left),
            right: editor(right, new_rows, Side::Right),
            scroll: Point::default(),
            _subscriptions: subscriptions,
            realign: None,
        }
    }

    // Only compare text; do not run Git or re-create an input handler per edit.
    // Dropping this task when switching files also drops the pending result.
    fn realign(&mut self, cx: &mut Context<Self>) {
        let (Some(editors), Some(document)) = (&mut self.editors, &self.document) else {
            return;
        };
        let buffer = editors.right.read(cx).buffer.read(cx);
        let version = buffer.version;
        let large = buffer.text.len() + document.before.text().map_or(0, str::len) > 128 * 1024;
        let document = document.clone();
        let bg = cx.background_executor().clone();
        editors.realign = Some(cx.spawn(async move |this, cx| {
            if large {
                bg.timer(Duration::from_millis(80)).await;
            }
            let Ok(Some(after)) = this.read_with(cx, |this, cx| {
                let buffer = this.editors.as_ref()?.right.read(cx).buffer.read(cx);
                (buffer.version == version).then(|| {
                    if buffer.dirty() {
                        buffer.serialized()
                    } else {
                        buffer.saved_text().to_owned()
                    }
                })
            }) else {
                return;
            };
            let (after, hunks) = bg
                .spawn(async move {
                    let hunks = build_hunks(document.before.text().unwrap_or_default(), &after);
                    (after, hunks)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (Some(editors), Some(doc)) = (&this.editors, &mut this.document) else {
                    return;
                };
                if editors.right.read(cx).buffer.read(cx).version != version {
                    return;
                }
                editors.align(&hunks, cx);
                let doc = Arc::make_mut(doc);
                doc.hunks = hunks;
                doc.after.content = FileContent::Text(after);
                cx.notify();
            });
        }));
    }
}
