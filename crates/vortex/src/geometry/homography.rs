use nalgebra::{Matrix3, SMatrix, SVector};

/// Transforma un punto de pixel a coordenadas del mundo (metros) usando una
/// matriz de homografia 3x3, dividiendo por la coordenada homogenea `w`.
/// Devuelve `None` si el punto se proyecta hacia el horizonte de la camara
/// (`w` cercano a cero) o si el resultado no es finito.
pub fn pixel_to_world(px: f64, py: f64, h: &Matrix3<f64>) -> Option<(f64, f64)> {
    let w = h[(2, 0)] * px + h[(2, 1)] * py + h[(2, 2)];

    if w.abs() < 1e-6 {
        return None;
    }

    let x = (h[(0, 0)] * px + h[(0, 1)] * py + h[(0, 2)]) / w;
    let y = (h[(1, 0)] * px + h[(1, 1)] * py + h[(1, 2)]) / w;

    if x.is_finite() && y.is_finite() {
        Some((x, y))
    } else {
        None
    }
}

/// Calcula la matriz de homografia 3x3 a partir de 4 correspondencias
/// pixel -> mundo, usando DLT (Direct Linear Transform) con h33 fijo en 1.
/// Devuelve `Err` si el sistema es singular (puntos de control colineales
/// o duplicados) en vez de entrar en panic, ya que estos puntos suelen
/// venir de una calibracion de camara editada por un operador.
/// Los CUATRO puntos de correspondencia que definen una homografia.
///
/// Son cuatro y no una cantidad variable porque una homografia plana queda
/// determinada exactamente por cuatro pares: con tres no hay solucion unica
/// y con cinco habria que resolver por minimos cuadrados. Tenerlo en el tipo
/// convierte ese requisito en un error de compilacion en vez de uno en planta.
pub type QuadPoints = [(f64, f64); 4];

pub fn compute_homography(
    pixel_points: &QuadPoints,
    world_points: &QuadPoints,
) -> Result<Matrix3<f64>, &'static str> {
    let mut a = SMatrix::<f64, 8, 8>::zeros();
    let mut b = SVector::<f64, 8>::zeros();

    for i in 0..4 {
        let (px, py) = pixel_points[i];
        let (wx, wy) = world_points[i];
        let row_x = 2 * i;
        let row_y = 2 * i + 1;

        a[(row_x, 0)] = px;
        a[(row_x, 1)] = py;
        a[(row_x, 2)] = 1.0;
        a[(row_x, 6)] = -px * wx;
        a[(row_x, 7)] = -py * wx;
        b[row_x] = wx;

        a[(row_y, 3)] = px;
        a[(row_y, 4)] = py;
        a[(row_y, 5)] = 1.0;
        a[(row_y, 6)] = -px * wy;
        a[(row_y, 7)] = -py * wy;
        b[row_y] = wy;
    }

    let solution = a
        .lu()
        .solve(&b)
        .ok_or("sistema DLT singular: puntos de control colineales o duplicados")?;

    Ok(Matrix3::new(
        solution[0], solution[1], solution[2],
        solution[3], solution[4], solution[5],
        solution[6], solution[7], 1.0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control_points() -> (QuadPoints, QuadPoints) {
        // Frame de 1920x1080 mapeado a una zona de 10m x 5m del piso de planta.
        let pixel_points = [
            (0.0, 0.0),
            (1920.0, 0.0),
            (1920.0, 1080.0),
            (0.0, 1080.0),
        ];
        let world_points = [
            (0.0, 0.0),
            (10.0, 0.0),
            (10.0, 5.0),
            (0.0, 5.0),
        ];
        (pixel_points, world_points)
    }

    #[test]
    fn transforms_known_point_with_error_under_1cm() {
        let (pixel_points, world_points) = control_points();
        let h = compute_homography(&pixel_points, &world_points).expect("valid points");

        // Centro del frame -> centro de la zona en metros.
        let (x, y) = pixel_to_world(960.0, 540.0, &h).expect("finite result");

        assert!((x - 5.0).abs() < 0.01, "x esperado ~5.0, obtenido {x}");
        assert!((y - 2.5).abs() < 0.01, "y esperado ~2.5, obtenido {y}");
    }

    #[test]
    fn top_left_frame_corner_maps_to_world_origin() {
        let (pixel_points, world_points) = control_points();
        let h = compute_homography(&pixel_points, &world_points).expect("valid points");

        let (x, y) = pixel_to_world(0.0, 0.0, &h).expect("finite result");

        assert!((x - 0.0).abs() < 0.01, "x esperado ~0.0, obtenido {x}");
        assert!((y - 0.0).abs() < 0.01, "y esperado ~0.0, obtenido {y}");
    }

    #[test]
    fn compute_homography_with_duplicate_points_returns_err() {
        let (mut pixel_points, mut world_points) = control_points();
        // Duplica una correspondencia -> filas linealmente dependientes -> sistema DLT singular.
        pixel_points[3] = pixel_points[2];
        world_points[3] = world_points[2];

        let result = compute_homography(&pixel_points, &world_points);

        assert!(result.is_err(), "deberia fallar con Err en vez de panic");
    }

    #[test]
    fn pixel_to_world_returns_none_for_horizon_point() {
        // Matriz identidad modificada para que w se anule en (px, py) = (0, 0):
        // w = h[2][0]*px + h[2][1]*py + h[2][2] = 0*0 + 0*0 + 0.0 = 0
        let h = Matrix3::new(
            1.0, 0.0, 0.0,
            0.0, 1.0, 0.0,
            0.0, 0.0, 0.0,
        );

        let result = pixel_to_world(0.0, 0.0, &h);

        assert!(result.is_none(), "w cercano a cero debe devolver None, no NaN/Inf");
    }
}
