use crate::reason::{any_nan, Reason};

pub fn judge(paint_p: f64, grain: impl FnOnce() -> f64) -> Option<Reason> {
    if any_nan(&[paint_p]) {
        return Some(Reason::Unmeasured);
    }
    if paint_p >= 0.45 {
        return Some(Reason::Painting);
    }
    if paint_p < 0.25 {
        return None;
    }
    let g = grain();
    if any_nan(&[g]) {
        return Some(Reason::Unmeasured);
    }
    (g >= 3.8).then_some(Reason::Painting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// CLIP で「写真」より「絵画」の文章に寄る割合が0.45以上なら、ざらつきに関係なく弾くこと（油絵 dG_362507 0.79・ケシの油絵 dH_158806 などを拾い、残る写真の巻き込みは色の濃い紅葉の湖 dE_38098・氷河 dB_22595 など4件にとどまる）
    #[test]
    fn test_painting_share_rule() {
        assert_eq!(judge(0.45, || 0.0), Some(Reason::Painting));
        assert_eq!(judge(0.4499, || 0.0), None);
    }

    /// 割合が0.25以上0.45未満でも、ざらつきが3.8以上なら弾くこと（雲の絵 feed_0110 0.37・4.00、水彩の動物 feed_0117 0.31・3.85 を、平らな所に乗る画布の目や絵の具の粒で拾うため。写真の巻き込みは検証データで5件）
    #[test]
    fn test_grain_rule() {
        assert_eq!(judge(0.25, || 3.8), Some(Reason::Painting));
        assert_eq!(judge(0.25, || 3.7999), None);
        assert_eq!(judge(0.4499, || 3.8), Some(Reason::Painting));
    }

    /// 割合が0.25未満なら、ざらつきが大きくても通すこと（ざらつきだけでは森や木の写真と絵を分けられないため。雪の黄葉 feed_0613 0.21・4.06、木のトンネル feed_0780 0.11・4.33 は写真）
    #[test]
    fn test_grain_alone_passes() {
        assert_eq!(judge(0.2499, || 100.0), None);
    }

    /// ざらつきは割合が0.25以上0.45未満のときだけ測ること（大きい画像を測り直す手間を、必要なときに限るため）
    #[test]
    fn test_grain_measured_only_when_needed() {
        let calls = Cell::new(0);
        let count = || {
            calls.set(calls.get() + 1);
            5.0
        };
        judge(0.45, count);
        judge(0.2499, count);
        assert_eq!(calls.get(), 0);
        judge(0.3, count);
        assert_eq!(calls.get(), 1);
    }

    /// 割合かざらつきが計算できなかった（NaN の）ときは「未測定」として弾くこと（比べても当てはまらず、黙って通ってしまうのを防ぐため）
    #[test]
    fn test_nan_is_unmeasured() {
        assert_eq!(judge(f64::NAN, || 0.0), Some(Reason::Unmeasured));
        assert_eq!(judge(0.3, || f64::NAN), Some(Reason::Unmeasured));
    }
}
