use super::*;

impl FileView {
    pub(crate) fn key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.preview_active() {
            return self.preview_key(key, window, cx);
        }
        if self.lsp_ui.documentation.is_some() {
            return self.documentation_key(key, window, cx);
        }
        if self.surface.is_composing() {
            return false;
        }
        if self.vim.mode == Mode::Normal
            && self.vim.pending.is_empty()
            && text_key(key) == "q"
            && !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.platform
            && self.shared.read(cx).macros.running
        {
            return true;
        }
        if self.vim.mode == Mode::Normal
            && self.vim.pending.is_empty()
            && text_key(key) == "q"
            && !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.platform
            && self.shared.read(cx).macros.recording.is_some()
            && !self.shared.read(cx).macros.running
        {
            self.stop_recording(cx);
            return true;
        }
        // A pending character is data, even when it is K, Space, a colon, etc.
        if self.vim.mode.is_insert() && self.insert.as_ref().is_some_and(|s| s.literal_next) {
            self.record_insert_key(key);
            return self.insert_key(key, window, cx);
        }
        if self.vim.pending.is_empty()
            && !self.insert.as_ref().is_some_and(|s| s.register_pending)
            && self.lsp_key(key, window, cx)
        {
            return true;
        }
        if self.diff_side().is_some()
            && !self.search_open
            && !self.pending()
            && (key.modifiers.platform || key.modifiers.control)
            && !key.modifiers.alt
            && self.diff_shortcut(key, window, cx)
        {
            return true;
        }
        let escape = crate::keymap::Key::from_keystroke(key).is_cancel_alias();
        if escape {
            if self.search_open {
                if self.search.read(cx).is_composing() {
                    return false;
                }
                self.end_search(false, window, cx);
            } else if self.vim.mode.is_insert() {
                self.record_insert_key(key);
                if key.modifiers.control && key.key == "c" {
                    if let Some(session) = &mut self.insert {
                        session.count = 1;
                    }
                }
                self.finish_insert(window, cx);
            } else {
                self.insert = None;
                if self.vim.mode == Mode::Normal {
                    self.clear_search_highlights();
                }
                self.set_mode(Mode::Normal, cx);
                self.select(cx);
            }
            return true;
        }
        if self.search_open {
            return self.search_key(key, window, cx);
        }
        if key.modifiers.alt || key.modifiers.platform {
            return false;
        }
        if self.vim.mode.is_insert() {
            let handled = self.insert_key(key, window, cx);
            if handled {
                self.record_insert_key(key);
            }
            return handled;
        }
        let control;
        let k = if key.modifiers.control {
            match key.key.as_str() {
                "h" => "backspace",
                "j" => "j",
                "m" => "enter",
                "n" | "p" => return false, // User's existing bindings remain in force.
                _ => {
                    control = format!("ctrl-{}", key.key);
                    &control
                }
            }
        } else {
            text_key(key)
        };
        let Some(command) = self.vim.pending.feed(k, self.vim.mode) else {
            if self.vim.pending.is_empty() && self.shared.read(cx).macros.running {
                self.vim_error(format!("Invalid command: {k}"), window, cx);
            }
            cx.notify();
            return true;
        };
        self.execute(command, window, cx);
        if self.insert.as_ref().is_some_and(|s| s.temporary_normal) && self.vim.mode == Mode::Normal
        {
            if let Some(session) = &mut self.insert {
                session.temporary_normal = false;
            }
            self.set_mode(Mode::Insert, cx);
            self.select(cx);
        }
        true
    }

    fn diff_shortcut(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match key.key.as_str() {
            "v" | "x" | "s" if self.read_only() => {
                self.vim_error("This side of the diff is read-only", window, cx);
            }
            "c" | "x" if self.vim.mode.is_visual() => {
                let op = if key.key == "c" {
                    Operator::Yank
                } else {
                    Operator::Delete
                };
                let target = visual_target(&self.buffer.read(cx).text, &self.vim, self.indent);
                self.operate(op, target, Some('+'), 1, window, cx);
            }
            "v" => {
                if self.vim.mode.is_insert() {
                    if let Some(item) = cx.read_from_clipboard() {
                        gpui_kit::EntityInputHandler::paste(self, item, window, cx);
                    }
                } else {
                    self.paste(true, false, Some('+'), 1, window, cx);
                }
            }
            "s" => self.save(window, cx),
            _ => return false,
        }
        true
    }

    fn insert_key(&mut self, key: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.insert.is_none() {
            self.insert = Some(InsertSession::new(self.vim.cursor, 1));
        }
        let k = text_key(key);
        if self.insert.as_ref().is_some_and(|s| s.control_g) {
            self.insert.as_mut().unwrap().control_g = false;
            if k == "u" {
                self.break_insert(false, cx);
                self.shared
                    .update(cx, |shared, _| shared.macros.generation += 1);
            }
            return true;
        }
        if self.insert.as_ref().is_some_and(|s| s.register_pending) {
            if key.modifiers.control && matches!(key.key.as_str(), "r" | "o" | "p") {
                return true;
            }
            if let Some(session) = &mut self.insert {
                session.register_pending = false;
            }
            if let Some(register) = k.chars().next().filter(|_| k.chars().count() == 1) {
                if let Some(value) = self.read_register(Some(register), cx) {
                    self.type_text(&value.text(), window, cx);
                }
            }
            return true;
        }
        if self.insert.as_ref().is_some_and(|s| s.literal_next) {
            if let Some(session) = &mut self.insert {
                session.literal_next = false;
            }
            let literal = if key.modifiers.control {
                key.key
                    .chars()
                    .next()
                    .filter(|c| c.is_ascii())
                    .map(|c| char::from(c.to_ascii_uppercase() as u8 & 0x1f).to_string())
            } else {
                match key.key.as_str() {
                    "enter" => Some("\n".into()),
                    "tab" => Some("\t".into()),
                    _ if k.chars().count() == 1 => Some(k.into()),
                    _ => None,
                }
            };
            if let Some(text) = literal {
                self.type_text(&text, window, cx);
            }
            return true;
        }
        if key.modifiers.control {
            let text = self.buffer.read(cx).text.clone();
            let at = self.vim.cursor;
            match key.key.as_str() {
                "n" | "p" => return false,
                "g" => {
                    self.insert.as_mut().unwrap().control_g = true;
                }
                "a" | "@" => {
                    let inserted = self.shared.read(cx).last_insert.clone();
                    self.type_text(&inserted, window, cx);
                    if key.key == "@" {
                        self.finish_insert(window, cx);
                    }
                }
                "s" => self.integration("signature", 1, false, window, cx),
                "r" => {
                    if let Some(session) = &mut self.insert {
                        session.register_pending = true;
                    }
                }
                "v" | "q" => {
                    if let Some(session) = &mut self.insert {
                        session.literal_next = true;
                    }
                }
                "h" => {
                    if self.restore_replaced(window, cx) {
                        return true;
                    }
                    if at > 0 {
                        let from = prev(&text, at);
                        self.replace(from..at, "", from, window, cx);
                    }
                }
                "j" | "m" => self.type_text("\n", window, cx),
                "w" => {
                    let from = word_backward(&text, at, 1, false).max(start(&text, at));
                    self.replace(from..at, "", from, window, cx);
                }
                "u" => {
                    let from = self
                        .insert
                        .as_ref()
                        .map_or(start(&text, at), |s| s.start.max(start(&text, at)).min(at));
                    self.replace(from..at, "", from, window, cx);
                }
                "t" | "d" => {
                    let target = ResolvedTarget::line(line_range(&text, at, at));
                    let op = if key.key == "t" {
                        Operator::Indent
                    } else {
                        Operator::Outdent
                    };
                    if let Some(mut tx) =
                        plan_operator(&text, &self.vim, op, &target, self.indent, 1)
                    {
                        if let Some(edit) = tx.edits.first() {
                            tx.cursor_after = if at >= edit.range.end {
                                at + edit.replacement.len() - edit.range.len()
                            } else {
                                edit.range.start + edit.replacement.len()
                            };
                            if let Some(session) = &mut self.insert {
                                session.start = session.start.min(tx.cursor_after);
                                session.count = 1;
                            }
                        }
                        self.commit_transaction(tx, window, cx);
                    }
                }
                "e" | "y" => {
                    let current = row(&text, at);
                    let wanted = if key.key == "e" {
                        current + 1
                    } else {
                        current.saturating_sub(1)
                    };
                    if wanted != current {
                        let line = line_at(&text, wanted);
                        let pos = at_column(
                            &text,
                            line,
                            display_column(&text, at, self.indent),
                            self.indent,
                        );
                        if row(&text, line) == wanted && pos < end(&text, line) {
                            self.type_text(&text[pos..next(&text, pos)], window, cx);
                        }
                    }
                }
                "o" => {
                    if let Some(session) = &mut self.insert {
                        session.temporary_normal = true;
                        session.count = 1;
                    }
                    self.vim.cursor = normal_cursor(&text, at);
                    self.set_mode(Mode::Normal, cx);
                    self.select(cx);
                }
                "left" | "right" | "home" | "end" => {
                    self.break_insert(true, cx);
                    let buffer = self.buffer.read(cx);
                    let new_cursor = match key.key.as_str() {
                        "left" => word_backward(&buffer.text, at, 1, false),
                        "right" => word_forward(&buffer.text, at, 1, false),
                        "home" => 0,
                        "end" => buffer.text.len(),
                        _ => at,
                    };
                    self.vim.cursor = new_cursor;
                    self.select_and_notify_lsp(window, cx);
                    return true;
                }
                _ => {} // Do not fall through to Ctrl-a/select-all, Ctrl-x/cut, etc.
            }
            return true;
        }
        if key.key == "backspace" && self.restore_replaced(window, cx) {
            return true;
        }
        if key.key == "insert" {
            let mode = if self.vim.mode == Mode::Insert {
                Mode::Replace
            } else {
                Mode::Insert
            };
            self.set_mode(mode, cx);
            return true;
        }
        if matches!(
            key.key.as_str(),
            "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown"
        ) {
            self.break_insert(true, cx);
            let at = self.vim.cursor;
            let next_cursor = {
                let buffer = self.buffer.read(cx);
                let line = buffer.line_of(at);
                let line_start = buffer.line_start(line);
                let col = display_column(&buffer.text, at, self.indent);
                match key.key.as_str() {
                    "left" => prev(&buffer.text, at),
                    "right" => next(&buffer.text, at),
                    "home" => line_start,
                    "end" => buffer.line_end(line),
                    "up" | "down" | "pageup" | "pagedown"
                        if self.surface.projection.has_wraps() =>
                    {
                        let down = matches!(key.key.as_str(), "down" | "pagedown");
                        let step = if key.key.starts_with("page") {
                            self.surface.viewport_rows().saturating_sub(2).max(1)
                        } else {
                            1
                        };
                        self.move_screen_rows(buffer, at, down, step)
                    }
                    "up" => {
                        let target_line = line.saturating_sub(1);
                        let s = buffer.line_start(target_line);
                        at_column(&buffer.text, s, col, self.indent)
                    }
                    "down" => {
                        let target_line = (line + 1).min(buffer.line_count().saturating_sub(1));
                        let s = buffer.line_start(target_line);
                        at_column(&buffer.text, s, col, self.indent)
                    }
                    "pageup" | "pagedown" => {
                        let step = self.surface.visible_row_range.len().saturating_sub(2).max(1);
                        let target_line = if key.key == "pageup" {
                            line.saturating_sub(step)
                        } else {
                            (line + step).min(buffer.line_count().saturating_sub(1))
                        };
                        let s = buffer.line_start(target_line);
                        at_column(&buffer.text, s, col, self.indent)
                    }
                    _ => at,
                }
            };
            self.vim.cursor = next_cursor;
            self.select_and_notify_lsp(window, cx);
            return true;
        }
        match key.key.as_str() {
            "backspace" => {
                let at = self.vim.cursor;
                if at > 0 {
                    let from = prev(&self.buffer.read(cx).text, at);
                    self.replace(from..at, "", from, window, cx);
                }
                return true;
            }
            "delete" => {
                let at = self.vim.cursor;
                let to = next(&self.buffer.read(cx).text, at);
                if to > at {
                    self.replace(at..to, "", at, window, cx);
                }
                return true;
            }
            "enter" => {
                self.type_text("\n", window, cx);
                return true;
            }
            "tab" => {
                let spaces = " ".repeat(self.indent.max(1));
                self.type_text(&spaces, window, cx);
                return true;
            }
            _ => {}
        }
        false
    }
    fn break_insert(&mut self, restart: bool, cx: &mut Context<Self>) {
        if restart {
            self.finish_change(cx);
            self.change = Some(RepeatableChange {
                command: ParsedCommand {
                    action: Action::Insert(match self.vim.mode {
                        Mode::Replace => "R",
                        Mode::VirtualReplace => "gR",
                        _ => "i",
                    }),
                    count: 1,
                    explicit_count: false,
                    register: None,
                    forced: None,
                },
                visual: None,
                input: Vec::new(),
            });
        }
        if let Some(session) = &mut self.insert {
            session.count = 1;
            session.block = None;
            session.replace_undo.clear();
            session.restart_at_cursor |= restart;
        }
        self.buffer.update(cx, |buffer, _| buffer.end_insert());
    }
    fn restore_replaced(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !matches!(self.vim.mode, Mode::Replace | Mode::VirtualReplace) {
            return false;
        }
        let tx = self.insert.as_mut().and_then(|session| {
            if session
                .replace_undo
                .last()
                .is_some_and(|tx| tx.cursor_before == self.vim.cursor)
            {
                session.replace_undo.pop()
            } else {
                None
            }
        });
        if let Some(tx) = tx {
            self.commit_transaction(tx, window, cx);
            true
        } else {
            false
        }
    }
    fn resolve(
        &mut self,
        target: &Target,
        command: &ParsedCommand,
        operator: Option<Operator>,
        cx: &mut Context<Self>,
    ) -> Option<ResolvedTarget> {
        let mut resolved = if operator.is_some()
            && matches!(target, Target::Lines)
            && let Some(to) = self.folded_motion(true, command.count.saturating_sub(1), cx)
        {
            motion_target(
                &self.buffer.read(cx).text,
                self.vim.cursor,
                to,
                true,
                false,
                operator,
                command.forced,
                self.indent,
            )
        } else {
            self.resolve_raw(target, command, operator, cx)?
        };
        if operator.is_some() && self.fold_enabled && resolved.kind == SelectionKind::Line {
            let text = &self.buffer.read(cx).text;
            for range in &mut resolved.ranges {
                let mut from = row(text, range.start);
                let mut to = row(text, prev(text, range.end));
                loop {
                    let before = (from, to);
                    for (fold, closed) in &self.folds {
                        if *closed && fold.start <= to && from < fold.end {
                            from = from.min(fold.start);
                            to = to.max(fold.end - 1);
                        }
                    }
                    if (from, to) == before {
                        break;
                    }
                }
                *range = line_range(text, line_at(text, from), line_at(text, to));
            }
        }
        Some(resolved)
    }
    fn move_screen_rows(&self, buffer: &FileBuffer, at: usize, down: bool, count: usize) -> usize {
        let (row, x) = self.surface.display_position(buffer, at, self.indent);
        let target = self.surface.projection.move_text_rows(row, down, count);
        self.surface.offset_at_row(buffer, target, x, self.indent)
    }

    /// Only screen motions traverse continuations. Plain j/k and 0/$ still
    /// operate on the original buffer lines, including in operator-pending mode.
    fn wrapped_motion(&self, key: &str, count: usize, cx: &App) -> Option<usize> {
        if !self.surface.projection.has_wraps() {
            return None;
        }
        let buffer = self.buffer.read(cx);
        let at = self.vim.cursor;
        match key {
            "gj" | "gk" | "down" | "up" => {
                let down = matches!(key, "gj" | "down");
                Some(self.move_screen_rows(buffer, at, down, count))
            }
            "g0" | "g^" | "g$" | "gm" => {
                let (row, _) = self.surface.display_position(buffer, at, self.indent);
                let width = self.surface.cache.wrap_width?;
                let x = match key {
                    "g$" => width,
                    "gm" => width * 0.5,
                    _ => px(0.),
                };
                let mut to = self.surface.offset_at_row(buffer, row, x, self.indent);
                if key == "g^" {
                    let last = self.surface.offset_at_row(buffer, row, width, self.indent);
                    while to < last && buffer.text[to..].starts_with(char::is_whitespace) {
                        to = next(&buffer.text, to);
                    }
                }
                Some(normal_cursor(&buffer.text, to))
            }
            _ => None,
        }
    }

    fn resolve_raw(
        &mut self,
        target: &Target,
        command: &ParsedCommand,
        operator: Option<Operator>,
        cx: &mut Context<Self>,
    ) -> Option<ResolvedTarget> {
        if matches!(target, Target::Search { .. } | Target::WordSearch { .. }) {
            return match self.resolve_search(target, command, cx) {
                Ok(target) => Some(target),
                Err(error) => {
                    self.command_error = Some(error.to_string());
                    None
                }
            };
        }
        if let Target::Mark {
            name,
            linewise,
            jump,
        } = target
        {
            return self.resolve_mark_target(
                *name,
                *linewise,
                *jump,
                operator,
                command.forced,
                cx,
            );
        }
        if let Target::Motion(Motion::Key(key)) = target {
            if let Some(to) = self.wrapped_motion(key, command.count, cx) {
                return Some(motion_target(
                    &self.buffer.read(cx).text,
                    self.vim.cursor,
                    to,
                    false,
                    key == "g$",
                    operator,
                    command.forced,
                    self.indent,
                ));
            }
            if matches!(key.as_str(), "j" | "k" | "up" | "down" | "gj" | "gk") {
                if let Some(to) = self.folded_motion(
                    matches!(key.as_str(), "j" | "down" | "gj"),
                    command.count,
                    cx,
                ) {
                    return Some(motion_target(
                        &self.buffer.read(cx).text,
                        self.vim.cursor,
                        to,
                        true,
                        false,
                        operator,
                        command.forced,
                        self.indent,
                    ));
                }
            }
        }
        if let Target::Motion(Motion::Find(find)) = target {
            self.shared
                .update(cx, |shared, _| shared.last_find = Some(*find));
        }
        if self.vim.mode == Mode::VisualBlock {
            self.vim.column = Some(if self.vim.block_eol {
                usize::MAX
            } else {
                self.vim.block_columns.1
            });
        }
        resolve_target(
            &self.buffer.read(cx).text,
            &self.vim,
            self.shared.read(cx),
            target,
            command.count,
            command.explicit_count,
            operator,
            command.forced,
            &self.geometry(cx),
        )
    }
    fn set_selection(&mut self, target: ResolvedTarget, source: &Target, cx: &mut Context<Self>) {
        let text = &self.buffer.read(cx).text;
        let old_column = display_column(text, self.vim.cursor, self.indent);
        if matches!(
            source,
            Target::Search { .. } | Target::WordSearch { .. } | Target::Mark { jump: true, .. }
        ) || matches!(source, Target::Motion(Motion::Key(k)) if matches!(k.as_str(), "gg" | "G" | "%" | "{" | "}" | "(" | ")" | "[[" | "]]" | "[]" | "][" | "H" | "M" | "L"))
        {
            self.remember_jump(cx);
        }
        self.reveal_folds(target.destination, false, cx);
        let text = &self.buffer.read(cx).text;
        if (matches!(source, Target::TextObject { .. }) && self.vim.mode.is_visual())
            || matches!(source, Target::Search { select: true, .. })
        {
            let Some(first) = target.ranges.first() else {
                return;
            };
            let last = target.ranges.last().unwrap();
            let reverse = matches!(
                source,
                Target::Search {
                    reverse: true,
                    select: true,
                    ..
                }
            );
            let preserve_anchor = matches!(source, Target::Search { select: true, .. })
                && self.vim.mode.is_visual();
            let match_end = if last.is_empty() {
                last.end
            } else {
                prev(text, last.end)
            };
            if preserve_anchor {
                self.vim.cursor = if reverse { first.start } else { match_end };
            } else {
                if reverse {
                    self.vim.anchor = match_end;
                    self.vim.cursor = first.start;
                } else {
                    self.vim.anchor = first.start;
                    self.vim.cursor = match_end;
                }
                if target.kind == SelectionKind::Line {
                    self.set_mode(Mode::VisualLine, cx);
                } else {
                    self.set_mode(Mode::Visual, cx);
                }
            }
            self.vim.column = None;
        } else {
            // A screen-row motion doesn't preserve the logical column across wraps.
            let vertical = matches!(source, Target::Motion(Motion::Key(key))
                if matches!(key.as_str(), "j" | "k") || (!self.surface.projection.has_wraps()
                    && matches!(key.as_str(), "up" | "down" | "gj" | "gk")));
            let line_end = matches!(source, Target::Motion(Motion::Key(key)) if matches!(key.as_str(), "$" | "end"));
            if vertical {
                self.vim.column.get_or_insert(old_column);
            } else {
                self.vim.column = if line_end { Some(usize::MAX) } else { None };
            }
            if self.vim.mode == Mode::VisualBlock && !vertical {
                self.vim.block_eol = line_end;
                self.vim.block_columns.1 = display_column(text, target.destination, self.indent);
            }
            self.vim.cursor = target.destination;
        }
        self.select(cx);
    }

    pub(super) fn execute_inner(
        &mut self,
        command: ParsedCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = self.vim.cursor;
        match command.action.clone() {
            Action::Target(target) => {
                if let Some(resolved) = self.resolve(&target, &command, None, cx) {
                    self.set_selection(resolved, &target, cx);
                    self.schedule_lsp_cursor(window, cx);
                    if self.focus.is_focused(window) {
                        window.invalidate_character_coordinates();
                    }
                } else if self.command_error.is_none()
                    && self.shared.read(cx).macros.running
                    && !self.shared.read(cx).macros.waiting
                {
                    self.command_error = Some("Motion failed".into());
                }
            }
            Action::Operate(op, target) => {
                let resolved = if let Some(target) = target {
                    self.resolve(&target, &command, Some(op), cx)
                } else {
                    Some(visual_target(
                        &self.buffer.read(cx).text,
                        &self.vim,
                        self.indent,
                    ))
                };
                if let Some(resolved) = resolved {
                    let shifts = if self.vim.mode.is_visual() {
                        command.count
                    } else {
                        1
                    };
                    self.operate(op, resolved, command.register, shifts, window, cx);
                } else if self.command_error.is_none() {
                    self.command_error = Some("Operator target not found".into());
                }
            }
            Action::Insert(placement) => self.begin_insert(placement, command.count, window, cx),
            Action::Visual(kind) => {
                let mode = match kind {
                    SelectionKind::Character => Mode::Visual,
                    SelectionKind::Line => Mode::VisualLine,
                    SelectionKind::Block => Mode::VisualBlock,
                };
                if mode == self.vim.mode {
                    self.set_mode(Mode::Normal, cx);
                } else {
                    if !self.vim.mode.is_visual() {
                        self.vim.anchor = at;
                    }
                    let (a_col, c_col) = {
                        let text = &self.buffer.read(cx).text;
                        (
                            display_column(text, self.vim.anchor, self.indent),
                            display_column(text, at, self.indent),
                        )
                    };
                    self.vim.block_columns = (a_col, c_col);
                    self.vim.block_eol = false;
                    self.set_mode(mode, cx);
                }
                self.select(cx);
            }
            Action::ExchangeEnds(horizontal) => {
                let text = self.buffer.read(cx).text.clone();
                if self.vim.mode == Mode::VisualBlock {
                    self.vim.block_eol = false;
                    std::mem::swap(&mut self.vim.block_columns.0, &mut self.vim.block_columns.1);
                    if horizontal {
                        self.vim.anchor = at_column(
                            &text,
                            start(&text, self.vim.anchor),
                            self.vim.block_columns.0,
                            self.indent,
                        );
                        self.vim.cursor = at_column(
                            &text,
                            start(&text, at),
                            self.vim.block_columns.1,
                            self.indent,
                        );
                    } else {
                        std::mem::swap(&mut self.vim.anchor, &mut self.vim.cursor);
                    }
                } else {
                    std::mem::swap(&mut self.vim.anchor, &mut self.vim.cursor);
                }
                self.select(cx);
            }
            Action::Reselect => {
                if let Some(selection) = self.vim.last_visual.clone() {
                    self.remember_visual();
                    {
                        let text = &self.buffer.read(cx).text;
                        self.vim.anchor = normal_cursor(text, selection.anchor);
                        self.vim.cursor = normal_cursor(text, selection.cursor);
                    }
                    self.vim.block_columns = selection.columns;
                    self.vim.block_eol = selection.eol;
                    self.set_mode(
                        match selection.kind {
                            SelectionKind::Character => Mode::Visual,
                            SelectionKind::Line => Mode::VisualLine,
                            SelectionKind::Block => Mode::VisualBlock,
                        },
                        cx,
                    );
                    self.select(cx);
                }
            }
            Action::Replace(c) => {
                let text = self.buffer.read(cx).text.clone();
                let target = if self.vim.mode.is_visual() {
                    visual_target(&text, &self.vim, self.indent)
                } else {
                    let mut to = at;
                    for _ in 0..command.count {
                        if to >= end(&text, at) {
                            return;
                        }
                        to = next(&text, to);
                    }
                    ResolvedTarget::character(at..to)
                };
                let edits = if self.vim.mode == Mode::VisualBlock {
                    plan_block_replace(&text, &target, c, self.indent)
                } else {
                    target
                        .ranges
                        .iter()
                        .map(|range| {
                            let replacement = if c == '\n' {
                                "\n".into()
                            } else {
                                let mut s = String::new();
                                let mut i = range.start;
                                while i < range.end {
                                    if text[i..].starts_with('\n') {
                                        s.push('\n');
                                    } else {
                                        s.push(c);
                                    }
                                    i = next(&text, i);
                                }
                                s
                            };
                            TextEdit {
                                range: range.clone(),
                                replacement,
                            }
                        })
                        .collect()
                };
                let cursor = if c == '\n' {
                    target.ranges[0].start + 1
                } else if self.vim.mode.is_visual() {
                    target.ranges[0].start
                } else {
                    at + c.len_utf8() * (command.count - 1)
                };
                self.set_mode(Mode::Normal, cx);
                self.commit_transaction(
                    EditTransaction {
                        edits,
                        cursor_before: at,
                        cursor_after: cursor,
                    },
                    window,
                    cx,
                );
            }
            Action::Paste { before, after } => {
                self.paste(before, after, command.register, command.count, window, cx)
            }
            Action::DeleteChars(backward) => {
                let text = self.buffer.read(cx).text.clone();
                let target = if self.vim.mode.is_visual() {
                    ResolvedTarget::line(line_range(&text, self.vim.anchor, at))
                } else {
                    let mut to = at;
                    for _ in 0..command.count {
                        to = if backward {
                            prev(&text, to).max(start(&text, at))
                        } else {
                            next(&text, to).min(end(&text, at))
                        };
                    }
                    ResolvedTarget::character(to.min(at)..to.max(at))
                };
                self.operate(Operator::Delete, target, command.register, 1, window, cx);
            }
            Action::LineEnd(op) => {
                let target = if self.vim.mode == Mode::VisualBlock {
                    let text = &self.buffer.read(cx).text;
                    let left = self.vim.block_columns.0.min(self.vim.block_columns.1);
                    Some(block_target_with_eol(
                        text,
                        self.vim.anchor,
                        at,
                        (left, left),
                        true,
                        self.indent,
                    ))
                } else if self.vim.mode.is_visual() {
                    let text = &self.buffer.read(cx).text;
                    Some(ResolvedTarget::line(line_range(text, self.vim.anchor, at)))
                } else {
                    self.resolve(
                        &Target::Motion(Motion::Key("$".into())),
                        &command,
                        Some(op),
                        cx,
                    )
                };
                if let Some(target) = target {
                    self.operate(op, target, command.register, 1, window, cx);
                }
            }
            Action::ChangeLines => {
                let target = {
                    let buffer = self.buffer.read(cx);
                    if self.vim.mode.is_visual() {
                        ResolvedTarget::line(line_range(&buffer.text, self.vim.anchor, at))
                    } else {
                        let line = buffer.line_of(at) + command.count - 1;
                        ResolvedTarget::line(line_range(
                            &buffer.text,
                            at,
                            buffer.line_start(line.min(buffer.line_count().saturating_sub(1))),
                        ))
                    }
                };
                self.operate(Operator::Change, target, command.register, 1, window, cx);
            }
            Action::SwapChars => {
                let text = self.buffer.read(cx).text.clone();
                let mut to = at;
                for _ in 0..command.count {
                    to = next(&text, to).min(end(&text, at));
                }
                if let Some(mut tx) = plan_operator(
                    &text,
                    &self.vim,
                    Operator::Swap,
                    &ResolvedTarget::character(at..to),
                    self.indent,
                    1,
                ) {
                    tx.cursor_after =
                        at + tx.edits.iter().map(|e| e.replacement.len()).sum::<usize>();
                    self.commit_transaction(tx, window, cx);
                }
            }
            Action::Join(space) => {
                let text = self.buffer.read(cx).text.clone();
                let (first, count) = if self.vim.mode.is_visual() {
                    let buffer = self.buffer.read(cx);
                    (
                        start(&text, at.min(self.vim.anchor)),
                        buffer.line_of(at.max(self.vim.anchor))
                            - buffer.line_of(at.min(self.vim.anchor))
                            + 1,
                    )
                } else {
                    (start(&text, at), command.count.max(2))
                };
                if let Some(tx) = plan_join(&text, at, first, count, space) {
                    self.set_mode(Mode::Normal, cx);
                    self.commit_transaction(tx, window, cx);
                }
            }
            Action::Number(increase) => {
                let text = self.buffer.read(cx).text.clone();
                if self.vim.mode.is_visual() {
                    let target = visual_target(&text, &self.vim, self.indent);
                    let mut edits = Vec::new();
                    for range in target.ranges {
                        for line in row(&text, range.start)..=row(&text, prev(&text, range.end)) {
                            if let Some(tx) = plan_number(
                                &text,
                                line_at(&text, line).max(range.start),
                                increase,
                                command.count,
                            ) {
                                edits.extend(tx.edits.into_iter().filter(|e| {
                                    e.range.start >= range.start && e.range.end <= range.end
                                }));
                            }
                        }
                    }
                    self.set_mode(Mode::Normal, cx);
                    self.commit_transaction(
                        EditTransaction {
                            edits,
                            cursor_before: at,
                            cursor_after: at,
                        },
                        window,
                        cx,
                    );
                } else if let Some(tx) = plan_number(&text, at, increase, command.count) {
                    self.commit_transaction(tx, window, cx);
                }
            }
            Action::Undo | Action::Redo => {
                for _ in 0..command.count {
                    self.undo(matches!(command.action, Action::Redo), window, cx);
                }
            }
            Action::Search(forward, _) => self.begin_search(command.clone(), forward, window, cx),
            Action::Repeat => {
                self.repeat_change(command.explicit_count.then_some(command.count), window, cx)
            }
            Action::Record(name) => self.record_macro(name, window, cx),
            Action::Replay(name) => self.replay_register(name, command.count, window, cx),
            Action::ReplayRecorded => {
                if let Some(name) = self.shared.read(cx).macros.last_recorded {
                    self.replay_register(name, command.count, window, cx);
                } else {
                    self.command_error = Some("No recorded macro".into());
                }
            }
            Action::SetMark(name) => self.set_mark(name, cx),
            Action::Jump(newer) => self.jump_history(newer, command.count, cx),
            Action::ChangeList(newer) => self.change_history(newer, command.count, cx),
            Action::InsertLast => self.insert_last(command.count, window, cx),
            Action::UndoTime(newer) => self.undo_time(newer, command.count, window, cx),
            Action::UndoLine => self.undo_line(window, cx),
            Action::Integration(name) => {
                self.integration(&name, command.count, command.explicit_count, window, cx)
            }
            Action::Scroll(key) => {
                self.scroll_key(&key, command.count, command.explicit_count, cx);
                self.schedule_lsp_cursor(window, cx);
            }
            Action::Save => self.save(window, cx),
        }
    }

    fn scroll_key(&mut self, key: &str, count: usize, explicit: bool, cx: &mut Context<Self>) {
        let geometry = self.geometry(cx);
        let height = self.surface.line_height;
        let cell = self.surface.cell_width;
        let mut offset = self.surface.scroll;
        let wrapped = self.surface.projection.has_wraps();
        let (current, new_cursor, new_column, disp_col) = {
            let buffer = self.buffer.read(cx);
            let max_line = buffer.line_count().saturating_sub(1);
            let disp_col = display_column(&buffer.text, self.vim.cursor, self.indent);
            let (current, last, start, rows, x) = if wrapped {
                let (row, x) = self
                    .surface
                    .display_position(buffer, self.vim.cursor, self.indent);
                (
                    row,
                    self.surface.projection.display_row_count().saturating_sub(1),
                    (-offset.y / height).floor() as usize,
                    self.surface.viewport_rows(),
                    x,
                )
            } else {
                (
                    buffer.line_of(self.vim.cursor),
                    max_line,
                    geometry.rows.start,
                    geometry.rows.len().max(1),
                    px(0.),
                )
            };
            let position = |row, col| {
                let at = if wrapped {
                    self.surface.offset_at_row(buffer, row, x, self.indent)
                } else {
                    at_column(&buffer.text, buffer.line_start(row), col, self.indent)
                };
                normal_cursor(&buffer.text, at)
            };
            match key {
                "ctrl-d" | "ctrl-u" | "ctrl-f" | "ctrl-b" | "pageup" | "pagedown" => {
                    let forward = matches!(key, "ctrl-d" | "ctrl-f" | "pagedown");
                    let half = matches!(key, "ctrl-d" | "ctrl-u");
                    let amount = if half {
                        if explicit { count } else { (rows / 2).max(1) }
                    } else {
                        rows.saturating_sub(2).max(1).saturating_mul(count)
                    };
                    let row = if forward {
                        current.saturating_add(amount).min(last)
                    } else {
                        current.saturating_sub(amount)
                    };
                    let col = self.vim.column.unwrap_or(disp_col);
                    let pos = position(row, col);
                    let (old_d, new_d) = if wrapped {
                        (current, row)
                    } else {
                        let projection = &self.surface.projection;
                        (
                            projection.line_to_display_row(current),
                            projection.line_to_display_row(buffer.line_of(pos)),
                        )
                    };
                    offset.y -= height * (new_d as f32 - old_d as f32);
                    (current, Some(pos), Some((!wrapped).then_some(col)), disp_col)
                }
                "ctrl-e" | "ctrl-y" => {
                    let forward = key == "ctrl-e";
                    let top = if forward {
                        start.saturating_add(count).min(last)
                    } else {
                        start.saturating_sub(count).min(last)
                    };
                    let row = current.clamp(top, (top + rows - 1).min(last));
                    let pos = position(row, disp_col);
                    let top_d = if wrapped {
                        top
                    } else {
                        self.surface.projection.line_block_start(top)
                    };
                    offset.y = -(height * top_d as f32);
                    (current, Some(pos), None, disp_col)
                }
                "zt" | "zz" | "zb" | "zenter" | "z." | "z-" => {
                    let mut pos = self.vim.cursor;
                    if explicit {
                        let target_line = count.saturating_sub(1).min(max_line);
                        pos = normal_cursor(&buffer.text, buffer.line_start(target_line));
                    }
                    if matches!(key, "zenter" | "z." | "z-") {
                        pos = first_nonblank(&buffer.text, pos);
                    }
                    let margin = if matches!(key, "zz" | "z.") {
                        rows / 2
                    } else if matches!(key, "zb" | "z-") {
                        rows.saturating_sub(1)
                    } else {
                        0
                    };
                    let target_d = self.surface.display_position(buffer, pos, self.indent).0;
                    offset.y = -(height * target_d.saturating_sub(margin) as f32);
                    (current, Some(pos), None, disp_col)
                }
                "zh" => {
                    offset.x += cell * count as f32;
                    (current, None, None, disp_col)
                }
                "zl" => {
                    offset.x -= cell * count as f32;
                    (current, None, None, disp_col)
                }
                "zH" => {
                    offset.x += cell * (geometry.columns / 2 * count) as f32;
                    (current, None, None, disp_col)
                }
                "zL" => {
                    offset.x -= cell * (geometry.columns / 2 * count) as f32;
                    (current, None, None, disp_col)
                }
                "zs" => {
                    offset.x = -(cell * disp_col as f32);
                    (current, None, None, disp_col)
                }
                "ze" => {
                    offset.x = -(cell * disp_col.saturating_sub(geometry.columns - 1) as f32);
                    (current, None, None, disp_col)
                }
                _ => return,
            }
        };
        let _ = (current, disp_col);
        if let Some(col) = new_column {
            self.vim.column = col;
        }
        if let Some(pos) = new_cursor {
            self.vim.cursor = pos;
        }
        self.surface.scroll = offset;
        self.surface.clamp_scroll(self.surface.text_bounds.size);
        self.surface.reveal_cursor = false;
        self.sync_selections(cx);
        cx.notify();
    }
}
