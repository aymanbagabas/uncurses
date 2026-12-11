use super::*;

macro_rules! assert_pair {
    ($push:path, $write:path $(, $arg:expr)* $(,)?) => {{
        let mut pushed = b"prefix".to_vec();
        let mut written = pushed.clone();
        $push(&mut pushed $(, $arg)*);
        $write(&mut written $(, $arg)*).unwrap();
        assert_eq!(pushed, written, stringify!($push));
    }};
}

macro_rules! assert_result_pair {
    ($push:path, $write:path $(, $arg:expr)* $(,)?) => {{
        let mut pushed = b"prefix".to_vec();
        let mut written = pushed.clone();
        $push(&mut pushed $(, $arg)*).unwrap();
        $write(&mut written $(, $arg)*).unwrap();
        assert_eq!(pushed, written, stringify!($push));
    }};
}

#[test]
fn every_public_writer_has_a_matching_push_form() {
    assert_pair!(
        charset::push_select_charset,
        charset::write_select_charset,
        1,
        1
    );
    assert_pair!(
        clipboard::push_set_clipboard,
        clipboard::write_set_clipboard,
        1,
        b"x"
    );
    assert_pair!(
        clipboard::push_request_clipboard,
        clipboard::write_request_clipboard,
        1
    );
    assert_pair!(
        clipboard::push_clear_clipboard,
        clipboard::write_clear_clipboard,
        1
    );
    assert_pair!(
        color::push_set_foreground_color,
        color::write_set_foreground_color,
        "x"
    );
    assert_pair!(
        color::push_set_background_color,
        color::write_set_background_color,
        "x"
    );
    assert_pair!(
        color::push_set_cursor_color,
        color::write_set_cursor_color,
        "x"
    );
    assert_pair!(
        color::push_set_palette_color,
        color::write_set_palette_color,
        1,
        "x"
    );
    assert_pair!(
        color::push_request_palette_color,
        color::write_request_palette_color,
        1
    );
    assert_pair!(
        color::push_reset_palette_color,
        color::write_reset_palette_color,
        1
    );
    assert_pair!(ctrl::push_ris, ctrl::write_ris);
    assert_pair!(
        ctrl::push_request_primary_da,
        ctrl::write_request_primary_da
    );
    assert_pair!(
        ctrl::push_request_secondary_da,
        ctrl::write_request_secondary_da
    );
    assert_pair!(
        ctrl::push_request_tertiary_da,
        ctrl::write_request_tertiary_da
    );
    assert_pair!(ctrl::push_request_xtversion, ctrl::write_request_xtversion);
    assert_pair!(cursor::push_cup, cursor::write_cup, 1, 1);
    assert_pair!(cursor::push_cuu, cursor::write_cuu, 1);
    assert_pair!(cursor::push_cud, cursor::write_cud, 1);
    assert_pair!(cursor::push_cuf, cursor::write_cuf, 1);
    assert_pair!(cursor::push_cub, cursor::write_cub, 1);
    assert_pair!(cursor::push_cha, cursor::write_cha, 1);
    assert_pair!(cursor::push_vpa, cursor::write_vpa, 1);
    assert_pair!(cursor::push_cnl, cursor::write_cnl, 1);
    assert_pair!(cursor::push_cpl, cursor::write_cpl, 1);
    assert_pair!(cursor::push_save_cursor, cursor::write_save_cursor);
    assert_pair!(cursor::push_restore_cursor, cursor::write_restore_cursor);
    assert_pair!(cursor::push_reverse_index, cursor::write_reverse_index);
    assert_pair!(cursor::push_index, cursor::write_index);
    assert_pair!(cursor::push_hvp, cursor::write_hvp, 1, 1);
    assert_pair!(cursor::push_hpa, cursor::write_hpa, 1);
    assert_pair!(cursor::push_hpr, cursor::write_hpr, 1);
    assert_pair!(cursor::push_vpr, cursor::write_vpr, 1);
    assert_pair!(cursor::push_cht, cursor::write_cht, 1);
    assert_pair!(
        cursor::push_save_cursor_position,
        cursor::write_save_cursor_position
    );
    assert_pair!(
        cursor::push_restore_cursor_position,
        cursor::write_restore_cursor_position
    );
    assert_pair!(
        cursor::push_set_pointer_shape,
        cursor::write_set_pointer_shape,
        "x"
    );
    assert_pair!(
        cursor::push_request_extended_cursor_position,
        cursor::write_request_extended_cursor_position
    );
    assert_pair!(
        cursor::push_cursor_style,
        cursor::write_cursor_style,
        cursor::CursorStyle::Default
    );
    assert_pair!(
        cursor::push_request_cursor_position,
        cursor::write_request_cursor_position
    );
    assert_pair!(cursor::push_tab, cursor::write_tab);
    assert_pair!(cursor::push_backtab, cursor::write_backtab, 1);
    assert_pair!(
        cwd::push_notify_working_directory,
        cwd::write_notify_working_directory,
        "x"
    );
    assert_pair!(
        drag_drop::push_drag_drop,
        drag_drop::write_drag_drop,
        &["x"],
        b"x"
    );
    assert_pair!(
        finalterm::push_finalterm,
        finalterm::write_finalterm,
        &["x"]
    );
    assert_pair!(finalterm::push_prompt_start, finalterm::write_prompt_start);
    assert_pair!(
        finalterm::push_command_start,
        finalterm::write_command_start
    );
    assert_pair!(
        finalterm::push_command_executed,
        finalterm::write_command_executed
    );
    assert_pair!(
        finalterm::push_command_finished,
        finalterm::write_command_finished,
        Some(1)
    );
    assert_pair!(focus::push_focus, focus::write_focus);
    assert_pair!(focus::push_blur, focus::write_blur);
    assert_result_pair!(
        glyph::push_glyph_register,
        glyph::write_glyph_register,
        &glyph::GlyphRegistration::new('\u{100000}', glyph::GlyphPayload::Glyf(b"x"))
    );
    assert_pair!(glyph::push_glyph_query, glyph::write_glyph_query, 'A');
    assert_result_pair!(
        glyph::push_glyph_query_grapheme,
        glyph::write_glyph_query_grapheme,
        "a\u{301}"
    );
    assert_pair!(
        glyph::push_glyph_clear,
        glyph::write_glyph_clear,
        Some('A'),
        glyph::GlyphReplies::All
    );
    assert_pair!(graphics::push_sixel, graphics::write_sixel, 1, 1, 1, b"x");
    assert_pair!(
        graphics::push_kitty_graphics,
        graphics::write_kitty_graphics,
        &["x"],
        b"x"
    );
    assert_pair!(
        hyperlink::push_hyperlink,
        hyperlink::write_hyperlink,
        "x",
        "x"
    );
    assert_pair!(
        inband::push_in_band_resize,
        inband::write_in_band_resize,
        1,
        1,
        1,
        1
    );
    assert_pair!(iterm2::push_iterm2, iterm2::write_iterm2, "x");
    assert_pair!(
        kitty::push_request_kitty_keyboard,
        kitty::write_request_kitty_keyboard
    );
    assert_pair!(
        kitty::push_set_kitty_keyboard,
        kitty::write_set_kitty_keyboard,
        kitty::KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        kitty::KittyKeyboardMode::Set
    );
    assert_pair!(
        kitty::push_push_kitty_keyboard,
        kitty::write_push_kitty_keyboard,
        kitty::KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
    );
    assert_pair!(
        kitty::push_pop_kitty_keyboard,
        kitty::write_pop_kitty_keyboard,
        1
    );
    assert_pair!(
        mode::push_set_mode,
        mode::write_set_mode,
        &[mode::Mode::ALT_SCREEN_SAVE_CURSOR, mode::Mode::INSERT]
    );
    assert_pair!(
        mode::push_reset_mode,
        mode::write_reset_mode,
        &[mode::Mode::ALT_SCREEN_SAVE_CURSOR, mode::Mode::INSERT]
    );
    assert_pair!(
        mode::push_request_mode,
        mode::write_request_mode,
        mode::Mode::ALT_SCREEN_SAVE_CURSOR
    );
    assert_pair!(
        mode::push_report_mode,
        mode::write_report_mode,
        mode::Mode::ALT_SCREEN_SAVE_CURSOR,
        mode::ModeSetting::Set
    );
    assert_pair!(notification::push_notify, notification::write_notify, "x");
    assert_pair!(
        notification::push_desktop_notification,
        notification::write_desktop_notification,
        "x",
        &["x"]
    );
    assert_pair!(
        palette::push_set_palette,
        palette::write_set_palette,
        1,
        1,
        1,
        1
    );
    assert_pair!(
        passthrough::push_screen_passthrough,
        passthrough::write_screen_passthrough,
        b"x",
        1
    );
    assert_pair!(
        passthrough::push_tmux_passthrough,
        passthrough::write_tmux_passthrough,
        b"x"
    );
    assert_result_pair!(
        program_resume::push_program_resume,
        program_resume::write_program_resume,
        &program_resume::ProgramResume::new(&["app"]),
        1,
        1,
        "dummy-token-replace-me"
    );
    assert_result_pair!(
        program_resume::push_program_resume_clear,
        program_resume::write_program_resume_clear,
        1,
        1,
        "dummy-token-replace-me"
    );
    assert_result_pair!(
        program_status::push_program_status,
        program_status::write_program_status,
        &program_status::ProgramStatus::new(program_status::ProgramStatusState::WORKING)
    );
    assert_pair!(
        progress::push_set_progress_bar,
        progress::write_set_progress_bar,
        1
    );
    assert_pair!(
        progress::push_set_error_progress_bar,
        progress::write_set_error_progress_bar,
        1
    );
    assert_pair!(
        progress::push_set_warning_progress_bar,
        progress::write_set_warning_progress_bar,
        1
    );
    assert_pair!(screen::push_ech, screen::write_ech, 1);
    assert_pair!(screen::push_rep, screen::write_rep, 1);
    assert_pair!(screen::push_ich, screen::write_ich, 1);
    assert_pair!(screen::push_dch, screen::write_dch, 1);
    assert_pair!(screen::push_el, screen::write_el, 1);
    assert_pair!(screen::push_ed, screen::write_ed, 1);
    assert_pair!(screen::push_erase_to_eol, screen::write_erase_to_eol);
    assert_pair!(screen::push_erase_line, screen::write_erase_line);
    assert_pair!(screen::push_erase_below, screen::write_erase_below);
    assert_pair!(screen::push_erase_screen, screen::write_erase_screen);
    assert_pair!(screen::push_insert_lines, screen::write_insert_lines, 1);
    assert_pair!(screen::push_delete_lines, screen::write_delete_lines, 1);
    assert_pair!(screen::push_scroll_up, screen::write_scroll_up, 1);
    assert_pair!(screen::push_scroll_down, screen::write_scroll_down, 1);
    assert_pair!(
        screen::push_scroll_region,
        screen::write_scroll_region,
        1,
        1
    );
    assert_pair!(
        screen::push_reset_scroll_region,
        screen::write_reset_scroll_region
    );
    assert_pair!(
        screen::push_set_left_right_margins,
        screen::write_set_left_right_margins,
        1,
        1
    );
    assert_pair!(screen::push_hts, screen::write_hts);
    assert_pair!(screen::push_tbc, screen::write_tbc, 1);
    assert_pair!(
        screen::push_reset_tab_stops_every_8,
        screen::write_reset_tab_stops_every_8,
        1
    );
    assert_pair!(sgr::push_sgr, sgr::write_sgr, &[&[1]]);
    assert_pair!(
        status::push_request_cursor_position,
        status::write_request_cursor_position
    );
    assert_pair!(
        status::push_request_extended_cursor_position,
        status::write_request_extended_cursor_position
    );
    assert_pair!(
        status::push_request_light_dark_report,
        status::write_request_light_dark_report
    );
    assert_pair!(
        status::push_request_visibility_report,
        status::write_request_visibility_report
    );
    assert_pair!(status::push_decrqss, status::write_decrqss, "x");
    assert_pair!(status::push_dsr_request, status::write_dsr_request, true, 1);
    assert_pair!(status::push_cpr, status::write_cpr, 1, 1);
    assert_pair!(status::push_decxcpr, status::write_decxcpr, 1, 1, 1);
    assert_pair!(status::push_decrpss, status::write_decrpss, true, "x");
    assert_pair!(
        status::push_light_dark_report,
        status::write_light_dark_report,
        true
    );
    assert_pair!(
        status::push_visibility_report,
        status::write_visibility_report,
        true
    );
    assert_pair!(termcap::push_xtgettcap, termcap::write_xtgettcap, &["x"]);
    assert_result_pair!(
        text_sizing::push_sized_text,
        text_sizing::write_sized_text,
        "x",
        text_sizing::TextSizing::default()
    );
    assert_pair!(
        title::push_window_title_and_icon,
        title::write_window_title_and_icon,
        "x"
    );
    assert_pair!(title::push_icon_name, title::write_icon_name, "x");
    assert_pair!(title::push_window_title, title::write_window_title, "x");
    assert_pair!(urxvt::push_urxvt_ext, urxvt::write_urxvt_ext, "x", &["x"]);
    assert_pair!(winop::push_window_op, winop::write_window_op, 1, &[1]);
    assert_pair!(
        xterm::push_set_key_modifier_options,
        xterm::write_set_key_modifier_options,
        1,
        Some(1)
    );
    assert_pair!(
        xterm::push_query_key_modifier_options,
        xterm::write_query_key_modifier_options,
        1
    );
}
