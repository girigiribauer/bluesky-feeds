use crate::reason::{any_nan, Reason};

pub fn judge(paint_p: f64) -> Option<Reason> {
    if any_nan(&[paint_p]) {
        return Some(Reason::Unmeasured);
    }
    (paint_p >= 0.45).then_some(Reason::Painting)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CLIP で「写真」より「絵画」の文章に寄る割合が0.45以上なら弾くこと（油絵 d24_30357 0.91・ケシの油絵 dH_158806 0.77 などを拾い、森・紅葉・湖・動物・霧の写真は写真側の文章に寄せて巻き込まない）
    #[test]
    fn test_painting_share_rule() {
        assert_eq!(judge(0.45), Some(Reason::Painting));
        assert_eq!(judge(0.4499), None);
    }

    /// 割合が計算できなかった（NaN の）ときは「未測定」として弾くこと（比べても当てはまらず、黙って通ってしまうのを防ぐため）
    #[test]
    fn test_nan_is_unmeasured() {
        assert_eq!(judge(f64::NAN), Some(Reason::Unmeasured));
    }
}
