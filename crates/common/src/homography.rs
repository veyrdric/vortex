//! Homografia 3x3: la UNICA implementacion del workspace.
//!
//! Antes vivia duplicada en `vortex::geometry::homography` (con `nalgebra`) y
//! en `pulse::homography` (3x3 a mano). Las dos tenian que coincidir al
//! milimetro o el motor y el dashboard discrepaban sobre donde cae una zona,
//! y SENTINEL habria sido la tercera copia. Vive aca porque los tres crates
//! necesitan lo mismo: convertir entre pixeles y metros con la calibracion de
//! `config/cameras.toml`.
//!
//! No usa `nalgebra`. Lo unico que requeria un solver era el DLT, que es un
//! sistema de 8x8 de tamaño fijo: entra en una eliminacion gaussiana con
//! pivoteo parcial de treinta lineas. A cambio, PULSE conserva la restriccion
//! que `zones.rs` documenta —no arrastrar el algebra lineal del motor— y el
//! workspace se queda sin esa dependencia.
//!
//! La matriz lleva la DIRECCION adentro: una calibrada pixel->mundo aplicada
//! al reves devuelve cualquier cosa. Por eso la funcion se llama `apply` y no
//! `pixel_to_world`: para ir en el otro sentido se usa `invert` primero.

/// Matriz de homografia en filas, tal como se escribe en `cameras.toml`.
pub type Matrix3 = [[f64; 3]; 3];

/// Los CUATRO puntos de correspondencia que definen una homografia.
///
/// Son cuatro y no una cantidad variable porque una homografia plana queda
/// determinada exactamente por cuatro pares: con tres no hay solucion unica
/// y con cinco habria que resolver por minimos cuadrados. Tenerlo en el tipo
/// convierte ese requisito en un error de compilacion en vez de uno en planta.
pub type QuadPoints = [(f64, f64); 4];

/// Aplica la transformacion homogenea (con division perspectiva) a un punto.
/// Devuelve `None` si el punto se proyecta al horizonte (`w` ~ 0) o si el
/// resultado no es finito: a la altura del horizonte la proyeccion no tiene
/// un punto del plano al cual corresponder.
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

/// Invierte una matriz 3x3 via la formula de la adjugada/cofactores, para
/// recorrer la homografia en el sentido contrario al que fue calibrada.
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

/// Calcula la matriz 3x3 a partir de 4 correspondencias origen -> destino,
/// usando DLT (Direct Linear Transform) con `h33` fijo en 1.
///
/// Devuelve `Err` si el sistema es singular (puntos de control colineales o
/// duplicados) en vez de entrar en panic: estos puntos salen de una medicion
/// en planta cargada a mano, y un operador que mide mal merece un mensaje, no
/// un proceso caido.
pub fn compute(from: &QuadPoints, to: &QuadPoints) -> Result<Matrix3, &'static str> {
    let mut a = [[0.0_f64; 8]; 8];
    let mut b = [0.0_f64; 8];

    for i in 0..4 {
        let (sx, sy) = from[i];
        let (dx, dy) = to[i];
        let row_x = 2 * i;
        let row_y = 2 * i + 1;

        a[row_x][0] = sx;
        a[row_x][1] = sy;
        a[row_x][2] = 1.0;
        a[row_x][6] = -sx * dx;
        a[row_x][7] = -sy * dx;
        b[row_x] = dx;

        a[row_y][3] = sx;
        a[row_y][4] = sy;
        a[row_y][5] = 1.0;
        a[row_y][6] = -sx * dy;
        a[row_y][7] = -sy * dy;
        b[row_y] = dy;
    }

    let h = solve(a, b).ok_or("sistema DLT singular: puntos de control colineales o duplicados")?;

    Ok([[h[0], h[1], h[2]], [h[3], h[4], h[5]], [h[6], h[7], 1.0]])
}

/// Eliminacion gaussiana con pivoteo parcial para el sistema 8x8 del DLT.
///
/// El pivoteo no es opcional: sin el, un punto de control con coordenada 0
/// (el origen del piso, que es justo el que todo el mundo elige como primer
/// punto) pone un cero en la diagonal y el sistema se cae siendo resoluble.
///
/// El umbral de singularidad es RELATIVO a la magnitud de los datos. Los
/// terminos del DLT son productos pixel x metro (~20.000 con un frame de
/// 1920 px), asi que un umbral absoluto declararia singular un sistema sano
/// o dejaria pasar uno degenerado segun la escala de la calibracion.
fn solve(mut a: [[f64; 8]; 8], mut b: [f64; 8]) -> Option<[f64; 8]> {
    let scale = a
        .iter()
        .flatten()
        .fold(0.0_f64, |max, v| max.max(v.abs()))
        .max(1.0);
    let tolerance = 1e-9 * scale;

    for col in 0..8 {
        let mut pivot = col;
        for row in (col + 1)..8 {
            if a[row][col].abs() > a[pivot][col].abs() {
                pivot = row;
            }
        }
        if a[pivot][col].abs() < tolerance {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);

        for row in (col + 1)..8 {
            let factor = a[row][col] / a[col][col];
            if factor == 0.0 {
                continue;
            }
            // `split_at_mut` para restarle la fila pivote a la fila actual:
            // son dos filas del MISMO array, y el prestamo mutable de una
            // bloquea la lectura de la otra.
            let (upper, lower) = a.split_at_mut(row);
            for (target, pivot) in lower[0].iter_mut().zip(upper[col].iter()).skip(col) {
                *target -= factor * pivot;
            }
            b[row] -= factor * b[col];
        }
    }

    let mut x = [0.0_f64; 8];
    for row in (0..8).rev() {
        // Terminos de las incognitas ya despejadas, que se restan antes de
        // despejar esta.
        let known_terms: f64 = a[row]
            .iter()
            .zip(x.iter())
            .skip(row + 1)
            .map(|(coefficient, solved)| coefficient * solved)
            .sum();
        x[row] = (b[row] - known_terms) / a[row][row];
    }

    x.iter().all(|v| v.is_finite()).then_some(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Calibracion de referencia: frame de 1920x1080 mapeado a 10 m x 5 m de
    /// piso. Es una vista cenital, sin perspectiva.
    fn control_points() -> (QuadPoints, QuadPoints) {
        let pixel_points = [(0.0, 0.0), (1920.0, 0.0), (1920.0, 1080.0), (0.0, 1080.0)];
        let world_points = [(0.0, 0.0), (10.0, 0.0), (10.0, 5.0), (0.0, 5.0)];
        (pixel_points, world_points)
    }

    /// Camara inclinada: el rectangulo del piso se ve como un TRAPECIO. Es el
    /// unico caso que ejercita la division perspectiva de verdad; una
    /// calibracion cenital la deja en 1.0 y no prueba nada.
    const TILTED_PIXEL: QuadPoints = [
        (200.0, 1000.0),
        (1720.0, 1000.0),
        (1200.0, 400.0),
        (720.0, 400.0),
    ];
    const TILTED_WORLD: QuadPoints = [(0.0, 0.0), (10.0, 0.0), (10.0, 8.0), (0.0, 8.0)];

    #[test]
    fn transforms_known_point_with_error_under_1cm() {
        // El primer punto de control es (0, 0), que pone un cero en la
        // diagonal del DLT: este test falla sin pivoteo parcial.
        let (pixel_points, world_points) = control_points();
        let h = compute(&pixel_points, &world_points).expect("valid points");

        // Centro del frame -> centro de la zona en metros.
        let (x, y) = apply(&h, 960.0, 540.0).expect("finite result");

        assert!((x - 5.0).abs() < 0.01, "x esperado ~5.0, obtenido {x}");
        assert!((y - 2.5).abs() < 0.01, "y esperado ~2.5, obtenido {y}");
    }

    #[test]
    fn top_left_frame_corner_maps_to_world_origin() {
        let (pixel_points, world_points) = control_points();
        let h = compute(&pixel_points, &world_points).expect("valid points");

        let (x, y) = apply(&h, 0.0, 0.0).expect("finite result");

        assert!((x - 0.0).abs() < 0.01, "x esperado ~0.0, obtenido {x}");
        assert!((y - 0.0).abs() < 0.01, "y esperado ~0.0, obtenido {y}");
    }

    /// La garantia que define al DLT: los cuatro pares medidos tienen que
    /// caer EXACTAMENTE donde el operador dijo que caen. Si el solver se
    /// equivoca, acá se ve antes que en ningun otro lado.
    #[test]
    fn the_four_control_points_map_exactly_onto_their_targets() {
        let h = compute(&TILTED_PIXEL, &TILTED_WORLD).expect("homografia valida");

        for (i, (px, py)) in TILTED_PIXEL.iter().enumerate() {
            let (x, y) = apply(&h, *px, *py).expect("punto finito");
            let (wx, wy) = TILTED_WORLD[i];
            assert!((x - wx).abs() < 1e-9, "punto {i}: x={x}, esperado {wx}");
            assert!((y - wy).abs() < 1e-9, "punto {i}: y={y}, esperado {wy}");
        }
    }

    #[test]
    fn a_perspective_homography_round_trips_through_invert() {
        let h = compute(&TILTED_PIXEL, &TILTED_WORLD).expect("homografia valida");
        let h_inv = invert(&h).expect("una homografia valida es invertible");

        // Puntos interiores del trapecio, incluido uno cerca del borde lejano
        // donde la division perspectiva pesa mas.
        for (px, py) in [(960.0, 900.0), (500.0, 700.0), (1400.0, 450.0)] {
            let (wx, wy) = apply(&h, px, py).expect("punto finito");
            let (back_x, back_y) = apply(&h_inv, wx, wy).expect("punto finito");

            assert!((back_x - px).abs() < 1e-6, "px={px} volvio como {back_x}");
            assert!((back_y - py).abs() < 1e-6, "py={py} volvio como {back_y}");
        }
    }

    /// Invertir la matriz y calibrar en el sentido inverso tienen que dar lo
    /// mismo: son dos caminos al mismo mapeo y el motor usa los dos.
    #[test]
    fn inverting_the_matrix_agrees_with_calibrating_in_reverse() {
        let world_to_pixel = compute(&TILTED_WORLD, &TILTED_PIXEL).expect("homografia valida");
        let inverted = invert(&compute(&TILTED_PIXEL, &TILTED_WORLD).expect("homografia valida"))
            .expect("invertible");

        for (wx, wy) in [(3.0, 2.0), (7.5, 6.0), (0.5, 7.5)] {
            let a = apply(&world_to_pixel, wx, wy).expect("punto finito");
            let b = apply(&inverted, wx, wy).expect("punto finito");

            assert!((a.0 - b.0).abs() < 1e-6, "x: {} vs {}", a.0, b.0);
            assert!((a.1 - b.1).abs() < 1e-6, "y: {} vs {}", a.1, b.1);
        }
    }

    #[test]
    fn compute_with_duplicate_points_returns_err() {
        let (mut pixel_points, mut world_points) = control_points();
        // Duplica una correspondencia -> filas linealmente dependientes -> sistema DLT singular.
        pixel_points[3] = pixel_points[2];
        world_points[3] = world_points[2];

        assert!(
            compute(&pixel_points, &world_points).is_err(),
            "deberia fallar con Err en vez de panic"
        );
    }

    #[test]
    fn compute_with_collinear_points_returns_err() {
        // Los cuatro puntos sobre una misma recta: no definen un plano.
        let collinear: QuadPoints = [(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (30.0, 30.0)];
        let (_, world_points) = control_points();

        assert!(compute(&collinear, &world_points).is_err());
    }

    #[test]
    fn apply_returns_none_for_horizon_point() {
        // Identidad modificada para que w se anule en (0, 0):
        // w = m[2][0]*x + m[2][1]*y + m[2][2] = 0*0 + 0*0 + 0.0 = 0
        let horizon: Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.0]];

        assert!(
            apply(&horizon, 0.0, 0.0).is_none(),
            "w cercano a cero debe devolver None, no NaN/Inf"
        );
    }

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
