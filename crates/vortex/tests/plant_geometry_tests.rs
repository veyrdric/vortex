use common::config::{RiskLevel, RiskZone, ZoneView};
use common::detection::BBox;
use vortex::geometry::rtree::ZoneIndex;
use vortex::geometry::sat::polygons_intersect;

/// Función auxiliar que simula el flujo real de VORTEX:
/// 1. Usa R-Tree para filtrar rápidamente.
/// 2. Usa SAT para confirmar colisión exacta.
fn detectar_intrusiones_exactas(bbox: &BBox, indice: &ZoneIndex) -> Vec<u32> {
    // 1. Filtrado rápido (R-Tree)
    let zonas_candidatas = indice.nearby_zones(bbox);

    // 2. Convertir el BBox a un polígono (rectángulo) para el SAT
    let bbox_poly = vec![
        (bbox.x_min, bbox.y_min),
        (bbox.x_max, bbox.y_min),
        (bbox.x_max, bbox.y_max),
        (bbox.x_min, bbox.y_max),
    ];

    // 3. Confirmación exacta (SAT)
    let mut intrusiones = Vec::new();
    for zone in zonas_candidatas {
        if polygons_intersect(&bbox_poly, &zone.polygon) {
            intrusiones.push(zone.zone.id);
        }
    }
    intrusiones.sort();
    intrusiones
}

const CAMERA: &str = "cam_test";

fn create_zone(id: u32, polygon: Vec<(f64, f64)>) -> RiskZone {
    RiskZone {
        id,
        name: format!("Zona {}", id),
        views: vec![ZoneView {
            camera_id: CAMERA.to_string(),
            polygon,
        }],
        risk: RiskLevel::Red,
        dwell_time_ms: 1000,
    }
}

// 10 CASOS GEOMÉTRICOS REALES EN PLANTA INDUSTRIAL
#[test]
fn caso_1_pasillo_seguro() {
    // Un pasillo entre dos máquinas. Obrero camina por el medio sin pisarlas.
    let maquina_izq = create_zone(1, vec![(0.0, 0.0), (10.0, 0.0), (10.0, 50.0), (0.0, 50.0)]);
    let maquina_der = create_zone(
        2,
        vec![(30.0, 0.0), (40.0, 0.0), (40.0, 50.0), (30.0, 50.0)],
    );
    let indice = ZoneIndex::for_camera(&[maquina_izq, maquina_der], CAMERA);

    // Obrero camina por X=20 (pasillo de 10 a 30)
    let obrero = BBox {
        x_min: 18.0,
        y_min: 20.0,
        x_max: 22.0,
        y_max: 25.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert!(
        intrusiones.is_empty(),
        "El obrero en pasillo seguro no debe disparar alarmas"
    );
}

#[test]
fn caso_2_pisando_linea_amarilla() {
    // Operario se acerca a un brazo robótico y pisa exactamente la línea (comparten borde)
    let zona_robot = create_zone(
        1,
        vec![(10.0, 10.0), (20.0, 10.0), (20.0, 20.0), (10.0, 20.0)],
    );
    let indice = ZoneIndex::for_camera(&[zona_robot], CAMERA);

    // Obrero termina exactamente en X=10
    let obrero = BBox {
        x_min: 5.0,
        y_min: 12.0,
        x_max: 10.0,
        y_max: 18.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert_eq!(
        intrusiones,
        vec![1],
        "Pisar la línea debe considerarse intrusión"
    );
}

#[test]
fn caso_3_zona_en_forma_de_l() {
    // Una zona de riesgo compleja alrededor de una esquina (polígono cóncavo/L invertida)
    // Nota: SAT puro requiere polígonos convexos. Una L se puede dividir en 2 rectángulos,
    // pero si se pasa como convexo, SAT lo tomará como su 'Convex Hull' (envolvente convexa).
    let zona_l = create_zone(
        1,
        vec![
            (0.0, 0.0),
            (20.0, 0.0),
            (20.0, 5.0),
            (5.0, 5.0),
            (5.0, 20.0),
            (0.0, 20.0),
        ],
    );
    let indice = ZoneIndex::for_camera(&[zona_l], CAMERA);

    // Obrero metido en la esquina interior de la L (zona segura teórica,
    // pero al usar envolvente convexa, el SAT asume colisión).
    // Esto es un test crítico para entender las limitaciones del Convex Hull en planta.
    let obrero = BBox {
        x_min: 10.0,
        y_min: 10.0,
        x_max: 15.0,
        y_max: 15.0,
    };
    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert_eq!(
        intrusiones,
        vec![1],
        "El SAT evaluará la envolvente convexa de la L"
    );
}

#[test]
fn caso_4_dos_zonas_solapadas() {
    // Obrero choca con el área de soldadura y el área de corte al mismo tiempo
    let soldadura = create_zone(1, vec![(0.0, 0.0), (15.0, 0.0), (15.0, 15.0), (0.0, 15.0)]);
    let corte = create_zone(
        2,
        vec![(10.0, 10.0), (25.0, 10.0), (25.0, 25.0), (10.0, 25.0)],
    );
    let indice = ZoneIndex::for_camera(&[soldadura, corte], CAMERA);

    // Obrero en (12, 12), está dentro de la intersección
    let obrero = BBox {
        x_min: 12.0,
        y_min: 12.0,
        x_max: 14.0,
        y_max: 14.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert_eq!(
        intrusiones,
        vec![1, 2],
        "Debe disparar ambas zonas simultáneamente"
    );
}

#[test]
fn caso_5_falso_positivo_rtree_salvado_por_sat() {
    // Una zona en diagonal (un rombo)
    let rombo = create_zone(
        1,
        vec![(10.0, 0.0), (20.0, 10.0), (10.0, 20.0), (0.0, 10.0)],
    );
    let indice = ZoneIndex::for_camera(std::slice::from_ref(&rombo), CAMERA);

    // Obrero en una de las esquinas del Bounding Box de la zona, pero FUERA del rombo.
    // El AABB (Envelope) de la zona es [0,0] a [20,20].
    // Si el obrero está en [18, 2], choca con el AABB pero NO con el polígono.
    let obrero = BBox {
        x_min: 18.0,
        y_min: 2.0,
        x_max: 19.0,
        y_max: 3.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert!(
        intrusiones.is_empty(),
        "El SAT debe descartar la falsa alarma del R-Tree"
    );
}

#[test]
fn caso_6_camion_cruzando_planta() {
    // Un vehículo muy largo (BBox inmenso)
    let deposito = create_zone(
        1,
        vec![(50.0, 50.0), (60.0, 50.0), (60.0, 60.0), (50.0, 60.0)],
    );
    let indice = ZoneIndex::for_camera(&[deposito], CAMERA);

    // Vehículo que cruza todo el eje X, su bbox es larguísimo y cruza la zona
    let camion = BBox {
        x_min: 0.0,
        y_min: 52.0,
        x_max: 100.0,
        y_max: 58.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&camion, &indice);
    assert_eq!(
        intrusiones,
        vec![1],
        "El camión intersecta la zona en su trayecto"
    );
}

#[test]
fn caso_7_zona_muy_pequena() {
    // Una fosa abierta o agujero en el piso (2x2 metros)
    let fosa = create_zone(
        1,
        vec![(10.0, 10.0), (12.0, 10.0), (12.0, 12.0), (10.0, 12.0)],
    );
    let indice = ZoneIndex::for_camera(&[fosa], CAMERA);

    // Obrero grande que la pisa con un solo pie (BBox solapa parcialmente)
    let obrero = BBox {
        x_min: 11.5,
        y_min: 9.0,
        x_max: 14.0,
        y_max: 11.5,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert_eq!(
        intrusiones,
        vec![1],
        "Pisado parcial de zona crítica dispara alerta"
    );
}

#[test]
fn caso_8_obrero_dentro_maquina_cero_huecos() {
    // Obrero metido completamente adentro de la máquina (ej. mantenimiento)
    let prensa = create_zone(1, vec![(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]);
    let indice = ZoneIndex::for_camera(&[prensa], CAMERA);

    let obrero = BBox {
        x_min: 5.0,
        y_min: 5.0,
        x_max: 15.0,
        y_max: 15.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert_eq!(
        intrusiones,
        vec![1],
        "Contención total es detectada por SAT"
    );
}

#[test]
fn caso_9_falsa_alarma_de_profundidad() {
    // Problema de profundidad (Oclusión por perspectiva).
    // Zona de riesgo al fondo de la imagen, obrero cerca de la cámara.
    let fondo = create_zone(
        1,
        vec![(10.0, 50.0), (20.0, 50.0), (20.0, 60.0), (10.0, 60.0)],
    );
    let indice = ZoneIndex::for_camera(&[fondo], CAMERA);

    // El Bounding Box de YOLO de un obrero gigante (cerca de la cámara)
    // se dibuja de Y=0 a Y=55, invadiendo el BBox de la zona,
    // PERO sus pies reales en el mapa homográfico están en Y=10.
    // Como VORTEX evalúa BBoxes transformados (o usará pies),
    // si el BBox total (sin filtro de pies) cruza, SAT marcará colisión.
    let obrero_gigante = BBox {
        x_min: 12.0,
        y_min: 0.0,
        x_max: 18.0,
        y_max: 55.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero_gigante, &indice);
    assert_eq!(
        intrusiones,
        vec![1],
        "Muestra que si no usamos el filtro de 'pies' o homografía, habrá falsa alarma"
    );
}

#[test]
fn caso_10_zona_dibujada_mal_por_admin() {
    // Administrador en el panel dibuja una línea en vez de un polígono por error (degenerado)
    let error_admin = create_zone(1, vec![(10.0, 10.0), (20.0, 20.0)]); // Solo 2 puntos
    let indice = ZoneIndex::for_camera(&[error_admin], CAMERA);

    let obrero = BBox {
        x_min: 10.0,
        y_min: 10.0,
        x_max: 20.0,
        y_max: 20.0,
    };

    let intrusiones = detectar_intrusiones_exactas(&obrero, &indice);
    assert!(
        intrusiones.is_empty(),
        "Un polígono degenerado se descarta, el sistema no crashea"
    );
}
