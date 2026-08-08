/// Evalúa si dos polígonos convexos se intersectan utilizando el
/// Teorema de Ejes Separables (Separating Axis Theorem - SAT).
pub fn poligonos_se_intersectan(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
    // Manejo de polígonos degenerados (vacíos, puntos o líneas)
    // Un polígono 2D válido debe tener al menos 3 vértices
    if a.len() < 3 || b.len() < 3 {
        return false;
    }

    // Función auxiliar para revisar los ejes de un polígono
    let check_polygon = |poly: &[(f64, f64)]| -> bool {
        for i in 0..poly.len() {
            let p1 = poly[i];
            let p2 = poly[(i + 1) % poly.len()];

            // Vector de la arista
            let edge = (p2.0 - p1.0, p2.1 - p1.1);
            
            // Si la arista es (0,0), es un polígono degenerado con puntos duplicados, lo saltamos
            if edge.0 == 0.0 && edge.1 == 0.0 {
                continue;
            }
            
            // Vector normal (perpendicular a la arista)
            let axis = (-edge.1, edge.0);
            
            // Proyectar ambos polígonos sobre el eje
            let (min_a, max_a) = project_polygon(a, axis);
            let (min_b, max_b) = project_polygon(b, axis);
            
            // Si hay un hueco (las proyecciones no se solapan), encontramos un eje separador
            if max_a < min_b || max_b < min_a {
                return false; 
            }
        }
        true
    };

    // Revisar los ejes (normales) del polígono A
    if !check_polygon(a) {
        return false;
    }
    // Revisar los ejes (normales) del polígono B
    if !check_polygon(b) {
        return false;
    }

    // Si ningún eje separa a los polígonos, entonces se intersectan
    true 
}

/// Proyecta todos los vértices de un polígono sobre un eje dado 
/// y retorna el valor mínimo y máximo de esa proyección (rango).
fn project_polygon(poly: &[(f64, f64)], axis: (f64, f64)) -> (f64, f64) {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;

    for &p in poly {
        let projection = p.0 * axis.0 + p.1 * axis.1;
        if projection < min {
            min = projection;
        }
        if projection > max {
            max = projection;
        }
    }
    (min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dos_cuadrados_superpuestos() {
        let a = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let b = vec![(5.0, 5.0), (15.0, 5.0), (15.0, 15.0), (5.0, 15.0)];
        assert!(poligonos_se_intersectan(&a, &b));
    }

    #[test]
    fn test_dos_cuadrados_separados() {
        let a = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let b = vec![(20.0, 20.0), (30.0, 20.0), (30.0, 30.0), (20.0, 30.0)];
        assert!(!poligonos_se_intersectan(&a, &b));
    }

    #[test]
    fn test_persona_en_borde_exacto_de_zona() {
        // La zona va de 10 a 20 en X. La persona termina en X=10. Comparten el borde exactamente.
        let zona = vec![(10.0, 0.0), (20.0, 0.0), (20.0, 10.0), (10.0, 10.0)];
        let persona = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        // En SAT, compartir el borde significa que no hay un hueco estricto, por lo tanto intersectan = true.
        assert!(poligonos_se_intersectan(&zona, &persona));
    }

    #[test]
    fn test_poligono_degenerado_no_paniquea() {
        // Polígonos con 0, 1 o 2 puntos, o puntos repetidos
        let vacio: Vec<(f64, f64)> = vec![];
        let un_punto = vec![(5.0, 5.0)];
        let linea = vec![(0.0, 0.0), (10.0, 10.0)];
        let normal = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        
        // No debe paniquear en ninguno de estos casos
        assert!(!poligonos_se_intersectan(&vacio, &normal));
        assert!(!poligonos_se_intersectan(&un_punto, &normal));
        
        // Una línea (2 puntos) ahora se descarta por seguridad (polígono degenerado)
        assert!(!poligonos_se_intersectan(&linea, &normal));
        
        // Una línea contra un cuadrado donde NO choca
        let linea_lejos = vec![(20.0, 20.0), (30.0, 30.0)];
        assert!(!poligonos_se_intersectan(&linea_lejos, &normal));
    }

    #[test]
    fn test_poligono_totalmente_dentro_de_otro() {
        let exterior = vec![(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)];
        let interior = vec![(5.0, 5.0), (10.0, 5.0), (10.0, 10.0), (5.0, 10.0)];
        assert!(poligonos_se_intersectan(&exterior, &interior));
    }

    #[test]
    fn test_triangulos_intersectados() {
        let a = vec![(0.0, 0.0), (10.0, 0.0), (5.0, 10.0)];
        let b = vec![(5.0, 5.0), (15.0, 5.0), (10.0, 15.0)];
        assert!(poligonos_se_intersectan(&a, &b));
    }

    #[test]
    fn test_triangulos_separados() {
        let a = vec![(0.0, 0.0), (10.0, 0.0), (5.0, 10.0)];
        let b = vec![(20.0, 20.0), (30.0, 20.0), (25.0, 30.0)];
        assert!(!poligonos_se_intersectan(&a, &b));
    }

    #[test]
    fn test_interseccion_solo_un_vertice() {
        // Se tocan exactamente en el punto (10, 10)
        let a = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let b = vec![(10.0, 10.0), (20.0, 10.0), (20.0, 20.0), (10.0, 20.0)];
        assert!(poligonos_se_intersectan(&a, &b));
    }
}
