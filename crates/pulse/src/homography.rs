//! Matriz de homografia 3x3 minima, sin `nalgebra`: PULSE no necesita
//! resolver DLT (eso ya lo hace `vortex::geometry::homography` para
//! calibrar), solo invertir la matriz ya calibrada (de `config/cameras.toml`)
//! y aplicarla en ambos sentidos (pixel<->mundo) para la API de zonas.

pub type Matrix3 = [[f64; 3]; 3];

/// Invierte una matriz 3x3 via la formula de la adjugada/cofactores.
/// Devuelve `None` si la matriz es singular (determinante ~0).
pub fn invert(m: &Matrix3) -> Option<Matrix3> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);

    if det.abs() < 1e-12 {
        return None;
    }
    let inv_det = 1.0 / det;

    Some([
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv_det,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv_det,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv_det,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv_det,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv_det,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv_det,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv_det,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv_det,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv_det,
        ],
    ])
}

/// Aplica la transformacion homogenea (con division perspectiva) a un punto.
/// Devuelve `None` si el punto se proyecta al horizonte (w ~ 0) o el
/// resultado no es finito. Misma semantica que `vortex::geometry::homography`.
pub fn apply(m: &Matrix3, x: f64, y: f64) -> Option<(f64, f64)> {
    let w = m[2][0] * x + m[2][1] * y + m[2][2];
    if w.abs() < 1e-6 {
        return None;
    }

    let out_x = (m[0][0] * x + m[0][1] * y + m[0][2]) / w;
    let out_y = (m[1][0] * x + m[1][1] * y + m[1][2]) / w;

    if out_x.is_finite() && out_y.is_finite() {
        Some((out_x, out_y))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_matrix_round_trips_any_point() {
        let identity: Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let inv = invert(&identity).expect("la identidad es invertible");

        let (x, y) = apply(&identity, 42.0, 7.0).expect("punto finito");
        assert!((x - 42.0).abs() < 1e-9);
        assert!((y - 7.0).abs() < 1e-9);

        let (x2, y2) = apply(&inv, x, y).expect("punto finito");
        assert!((x2 - 42.0).abs() < 1e-9);
        assert!((y2 - 7.0).abs() < 1e-9);
    }

    #[test]
    fn scaling_matrix_inverse_undoes_the_forward_transform() {
        // Mismo factor de escala que vortex::geometry::homography::tests:
        // 1920x1080 px -> 10m x 5.625m.
        let scale: Matrix3 = [
            [10.0 / 1920.0, 0.0, 0.0],
            [0.0, 5.625 / 1080.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        let inv = invert(&scale).expect("matriz de escala es invertible");

        let (world_x, world_y) = apply(&scale, 960.0, 540.0).expect("punto finito");
        assert!((world_x - 5.0).abs() < 1e-9);
        assert!((world_y - 2.8125).abs() < 1e-9);

        let (px, py) = apply(&inv, world_x, world_y).expect("punto finito");
        assert!((px - 960.0).abs() < 1e-6);
        assert!((py - 540.0).abs() < 1e-6);
    }

    #[test]
    fn singular_matrix_returns_none() {
        let singular: Matrix3 = [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        assert!(invert(&singular).is_none());
    }
}
