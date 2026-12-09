//! 复数行优先矩阵的小工具：l ≤ 8 的 Hermitian 正定系统。
//!
//! # 为什么不用 nalgebra / ndarray
//!
//! 这里的矩阵只出现在「逐 bin 的 l×l 正规方程」上，`l` 是喇叭数（2–8），
//! 而 bin 数可以到 983。每次求解都要拷贝一个 8×8 复矩阵 + 高斯消元，开销在 bin 循环里摊薄；
//! 引一个大矩阵库反而多一层泛型抽象，也让数值路径更难与 numpy 的 `np.linalg.solve` 对齐。
//!
//! # 为什么用部分主元的高斯消元而不是 Cholesky
//!
//! 加正则项之后 `H^H H + lam*scale*W^2` 理论上正定，但 `lam` 可以小到 1e-6、
//! 而 `H^H H` 在有近共线喇叭时可以条件数很差。部分主元的高斯消元在病态时给出
//! 「numpy 也会给出」的那个解，而 Cholesky 会直接开根号失败或放大误差。

/// 复数（行优先，长度 `n*n`）的 A x = b 求解。
///
/// 返回 `None` 表示矩阵奇异（主元在数值上为零）。
/// 与 `np.linalg.solve` 同解，差别在浮点末位。
pub fn cmat_solve(
    rows: usize,
    a_re: &[f64],
    a_im: &[f64],
    b_re: &[f64],
    b_im: &[f64],
) -> Option<(Vec<f64>, Vec<f64>)> {
    let n = rows;
    if n == 0 {
        return Some((Vec::new(), Vec::new()));
    }
    // INVARIANT: 缓冲区长度必须匹配 n×n / n。
    if a_re.len() != n * n || a_im.len() != n * n || b_re.len() != n || b_im.len() != n {
        return None;
    }
    let mut m_re = a_re.to_vec();
    let mut m_im = a_im.to_vec();
    let mut x_re = b_re.to_vec();
    let mut x_im = b_im.to_vec();

    for col in 0..n {
        // 部分主元：找到该列绝对值最大的行。
        let mut pivot = col;
        let mut best = m_re[col * n + col].hypot(m_im[col * n + col]);
        for row in (col + 1)..n {
            let value = m_re[row * n + col].hypot(m_im[row * n + col]);
            if value > best {
                best = value;
                pivot = row;
            }
        }
        // 主元为 0 或 NaN 都判奇异：写成 !(best > 0.0) 一次挡掉两种情况，
        // clippy 要求用 partial_cmp 明确表达「可能不可比」。
        if !matches!(best.partial_cmp(&0.0), Some(std::cmp::Ordering::Greater)) {
            return None;
        }
        if pivot != col {
            for k in 0..n {
                m_re.swap(col * n + k, pivot * n + k);
                m_im.swap(col * n + k, pivot * n + k);
            }
            x_re.swap(col, pivot);
            x_im.swap(col, pivot);
        }
        // 消元。
        let pr = m_re[col * n + col];
        let pi = m_im[col * n + col];
        let denom = pr * pr + pi * pi;
        for row in (col + 1)..n {
            let ar = m_re[row * n + col];
            let ai = m_im[row * n + col];
            // factor = A[row][col] / pivot
            let fr = (ar * pr + ai * pi) / denom;
            let fi = (ai * pr - ar * pi) / denom;
            if fr == 0.0 && fi == 0.0 {
                continue;
            }
            for k in col..n {
                let vr = m_re[row * n + k];
                let vi = m_im[row * n + k];
                m_re[row * n + k] = vr - (fr * m_re[col * n + k] - fi * m_im[col * n + k]);
                m_im[row * n + k] = vi - (fr * m_im[col * n + k] + fi * m_re[col * n + k]);
            }
            x_re[row] -= fr * x_re[col] - fi * x_im[col];
            x_im[row] -= fr * x_im[col] + fi * x_re[col];
        }
    }
    // 回代。
    for row in (0..n).rev() {
        let mut sr = x_re[row];
        let mut si = x_im[row];
        for k in (row + 1)..n {
            let vr = m_re[row * n + k];
            let vi = m_im[row * n + k];
            sr -= vr * x_re[k] - vi * x_im[k];
            si -= vr * x_im[k] + vi * x_re[k];
        }
        let pr = m_re[row * n + row];
        let pi = m_im[row * n + row];
        let denom = pr * pr + pi * pi;
        x_re[row] = (sr * pr + si * pi) / denom;
        x_im[row] = (si * pr - sr * pi) / denom;
    }
    Some((x_re, x_im))
}

/// Hermitian 正定系统的便捷入口：`a` 用行优先的 (re, im) 给，返回解。
pub fn solve_hermitian(
    rows: usize,
    a_re: &[f64],
    a_im: &[f64],
    b_re: &[f64],
    b_im: &[f64],
) -> Option<(Vec<f64>, Vec<f64>)> {
    cmat_solve(rows, a_re, a_im, b_re, b_im)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solves_identity_system() {
        // 2x2 单位阵 -> 解就是 b。
        let a_re = [1.0, 0.0, 0.0, 1.0];
        let a_im = [0.0; 4];
        let (x_re, x_im) = cmat_solve(2, &a_re, &a_im, &[3.0, -2.0], &[0.0, 0.0]).unwrap();
        assert_eq!(x_re, vec![3.0, -2.0]);
        assert_eq!(x_im, vec![0.0, 0.0]);
    }

    #[test]
    fn solves_hermitian_2x2() {
        // A = [[2, 1-i], [1+i, 3]]，b = [1, 0]。
        // 手算：x = A^{-1} b；det = 6 - |1-i|^2 = 6 - 2 = 4。
        // A^{-1} = (1/4) [[3, -(1-i)], [-(1+i), 2]] -> x = [0.75, -0.25-0.25i]
        let a_re = [2.0, 1.0, 1.0, 3.0];
        let a_im = [0.0, -1.0, 1.0, 0.0];
        let (x_re, x_im) = cmat_solve(2, &a_re, &a_im, &[1.0, 0.0], &[0.0, 0.0]).unwrap();
        assert!((x_re[0] - 0.75).abs() < 1e-12, "re0 {}", x_re[0]);
        assert!((x_re[1] + 0.25).abs() < 1e-12, "re1 {}", x_re[1]);
        assert!((x_im[1] + 0.25).abs() < 1e-12, "im1 {}", x_im[1]);
    }

    #[test]
    fn singular_matrix_returns_none() {
        let a_re = [1.0, 2.0, 2.0, 4.0];
        let a_im = [0.0; 4];
        assert!(cmat_solve(2, &a_re, &a_im, &[1.0, 1.0], &[0.0, 0.0]).is_none());
    }
}
