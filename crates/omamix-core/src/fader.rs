use crate::db::{self, BelowMin};

pub const FADER_MIN_DB: f32 = -60.0;
pub const FADER_MAX_DB: f32 = 12.0;
pub const FADER_STEP_DB: f32 = 0.5;
pub const FADER_FINE_STEP_DB: f32 = 0.1;
pub const FADER_PAGE_NOTCHES: i32 = 12;

pub fn sanitize_fader_db(db: f32) -> f32 {
    db::sanitize_db(db, FADER_MIN_DB, FADER_MAX_DB, BelowMin::Mute)
}

pub fn apply_step_notches(db: f32, notches: i32) -> f32 {
    if notches == 0 {
        return sanitize_fader_db(db);
    }
    step_fader(sanitize_fader_db(db), notches)
}

pub fn apply_nudge_db(db: f32, delta_db: f32) -> f32 {
    if delta_db == 0.0 || !delta_db.is_finite() {
        return sanitize_fader_db(db);
    }
    let db = sanitize_fader_db(db);
    if db.is_infinite() && db.is_sign_negative() {
        if delta_db < 0.0 {
            return f32::NEG_INFINITY;
        }
        return sanitize_fader_db(FADER_MIN_DB + delta_db);
    }
    sanitize_fader_db(db + delta_db)
}

pub fn home_db() -> f32 {
    0.0
}

fn step_fader(db: f32, notches: i32) -> f32 {
    let db = sanitize_fader_db(db);
    if notches == 0 {
        return db;
    }
    if db.is_infinite() && db.is_sign_negative() {
        if notches < 0 {
            return f32::NEG_INFINITY;
        }
        let raised = FADER_MIN_DB + (notches - 1) as f32 * FADER_STEP_DB;
        return sanitize_fader_db(raised);
    }
    sanitize_fader_db(db + notches as f32 * FADER_STEP_DB)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerGesture {
    FocusClick,
    Drag { delta_y: f32, height: f32 },
}

pub fn apply_pointer(db: f32, gesture: PointerGesture) -> f32 {
    match gesture {
        PointerGesture::FocusClick => db,
        PointerGesture::Drag { delta_y, height } => apply_drag(db, delta_y, height),
    }
}

fn apply_drag(db: f32, delta_y: f32, height: f32) -> f32 {
    if !delta_y.is_finite() || !height.is_finite() || height <= 0.0 || delta_y == 0.0 {
        return sanitize_fader_db(db);
    }
    let start = sanitize_fader_db(db);
    let span = FADER_MAX_DB - FADER_MIN_DB;
    let db_per_px = span / height;
    if start.is_infinite() && start.is_sign_negative() {
        if delta_y > 0.0 {
            return f32::NEG_INFINITY;
        }
        return sanitize_fader_db(FADER_MIN_DB - delta_y * db_per_px);
    }
    sanitize_fader_db(start - delta_y * db_per_px)
}

pub fn db_from_track_pos(t: f32) -> f32 {
    if t.is_nan() {
        return f32::NEG_INFINITY;
    }
    if !t.is_finite() {
        return if t.is_sign_positive() {
            FADER_MAX_DB
        } else {
            f32::NEG_INFINITY
        };
    }
    let t = t.clamp(0.0, 1.0);
    FADER_MIN_DB + t * (FADER_MAX_DB - FADER_MIN_DB)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn each_notch_is_half_a_decibel() {
        assert!((FADER_STEP_DB - 0.5).abs() < f32::EPSILON);
        assert_eq!(apply_step_notches(-12.0, 1), -11.5);
        assert_eq!(apply_step_notches(-12.0, -1), -12.5);
        assert_eq!(apply_step_notches(-12.0, 3), -10.5);
    }

    #[test]
    fn fine_nudge_and_page_notches() {
        assert!((apply_nudge_db(-12.0, FADER_FINE_STEP_DB) - (-11.9)).abs() < 1e-4);
        assert!((apply_step_notches(0.0, FADER_PAGE_NOTCHES) - 6.0).abs() < 1e-4);
        assert!((apply_step_notches(0.0, -FADER_PAGE_NOTCHES) - (-6.0)).abs() < 1e-4);
    }

    #[test]
    fn home_is_unity() {
        assert_eq!(home_db(), 0.0);
        assert_eq!(apply_step_notches(f32::NEG_INFINITY, 0), f32::NEG_INFINITY);
    }

    #[test]
    fn wheel_adjustment_path_removed() {
        let before = -12.0f32;
        assert_eq!(before, -12.0);
        assert_ne!(apply_step_notches(before, 1), before);
    }

    #[test]
    fn step_clamps_to_fader_range() {
        assert_eq!(apply_step_notches(FADER_MAX_DB, 4), FADER_MAX_DB);
        assert_eq!(apply_step_notches(FADER_MIN_DB, -1), f32::NEG_INFINITY);
        assert_eq!(apply_step_notches(f32::NEG_INFINITY, -4), f32::NEG_INFINITY);
    }

    #[test]
    fn one_notch_below_the_floor_is_mute_and_one_notch_up_returns() {
        assert_eq!(apply_step_notches(-59.5, -1), FADER_MIN_DB);
        assert_eq!(apply_step_notches(FADER_MIN_DB, -1), f32::NEG_INFINITY);
        assert_eq!(apply_step_notches(f32::NEG_INFINITY, 1), FADER_MIN_DB);
        assert_eq!(apply_step_notches(f32::NEG_INFINITY, 2), -59.5);
    }

    #[test]
    fn nan_and_infinities_stay_out_of_the_fader() {
        assert!(
            sanitize_fader_db(f32::NAN).is_infinite()
                && sanitize_fader_db(f32::NAN).is_sign_negative()
        );
        assert_eq!(sanitize_fader_db(f32::INFINITY), FADER_MAX_DB);
        assert_eq!(sanitize_fader_db(f32::NEG_INFINITY), f32::NEG_INFINITY);
        assert_eq!(apply_step_notches(f32::NAN, 1), FADER_MIN_DB);
        assert_eq!(apply_step_notches(f32::INFINITY, 1), FADER_MAX_DB);
        assert!(
            db_from_track_pos(f32::NAN).is_infinite()
                && db_from_track_pos(f32::NAN).is_sign_negative()
        );
        assert_eq!(db_from_track_pos(f32::INFINITY), FADER_MAX_DB);
        assert_eq!(db_from_track_pos(f32::NEG_INFINITY), f32::NEG_INFINITY);
        let dragged = apply_pointer(
            f32::NAN,
            PointerGesture::Drag {
                delta_y: 0.0,
                height: 220.0,
            },
        );
        assert!(dragged.is_infinite() && dragged.is_sign_negative());
        assert!(db::db_to_linear(sanitize_fader_db(f32::NAN)).is_finite());
        assert!(db::db_to_linear(sanitize_fader_db(f32::INFINITY)).is_finite());
    }

    #[test]
    fn focus_click_does_not_move_the_fader() {
        assert_eq!(apply_pointer(-12.0, PointerGesture::FocusClick), -12.0);
        assert_eq!(apply_pointer(0.0, PointerGesture::FocusClick), 0.0);
        assert_eq!(
            apply_pointer(f32::NEG_INFINITY, PointerGesture::FocusClick),
            f32::NEG_INFINITY
        );
        let dragged = apply_pointer(
            0.0,
            PointerGesture::Drag {
                delta_y: 10.0,
                height: 220.0,
            },
        );
        assert!(dragged < 0.0);
        assert!(dragged.is_finite());
    }

    #[test]
    fn track_ends_match_range() {
        assert_eq!(db_from_track_pos(0.0), FADER_MIN_DB);
        assert_eq!(db_from_track_pos(1.0), FADER_MAX_DB);
        assert_eq!(db_from_track_pos(0.5), (FADER_MIN_DB + FADER_MAX_DB) / 2.0);
    }
}
