//! La persona y su EPP son una sola entidad (ADR-16, con su enmienda del 30-11).
//!
//! El modelo de vision manda cada prenda como una caja aparte, con su propio
//! track. Este modulo decide, cuadro por cuadro, de que persona es cada caja y
//! que le falta a cada una. Son funciones puras: reciben las detecciones de un
//! cuadro y devuelven un `Role` por deteccion, sin tocar el motor, para
//! probarlas sin pipeline.
//!
//! Las prendas son una tabla (`GARMENTS`). La asociacion, la retencion, el
//! orden de las reglas y el cuadro de telemetria la recorren: agregar una
//! prenda es agregar una fila.

use common::detection::Detection;

use crate::fsm::states::EntityClass;

/// Fraccion minima del area de una caja de prenda que tiene que caer dentro de
/// la caja de una persona para asignarsela (ADR-16, decision 1).
pub const PPE_MIN_OVERLAP: f64 = 0.5;

/// Cuanto se conserva el ultimo estado de una prenda cuando el cuadro no trae
/// ninguna caja suya. Es la misma tolerancia que la salida de la FSM
/// (`EXIT_GRACE_MS`, VORTEX-73): una caja que el modelo pierde un cuadro no
/// puede borrar una falta, ni inventarla (ADR-16, decision 2).
pub const PPE_HOLD_MS: u64 = 1000;

/// Dos fracciones de area que difieren menos que esto se consideran iguales
/// para el desempate entre personas. Es solo ruido de coma flotante.
const FRACTION_EPSILON: f64 = 1e-9;

/// Una prenda: su nombre en el cuadro de telemetria y las dos clases con que
/// el modelo la detecta.
pub struct Garment {
    pub name: &'static str,
    pub positive: EntityClass,
    pub negative: EntityClass,
}

/// Cantidad de prendas de la tabla.
pub const GARMENT_COUNT: usize = GARMENTS.len();

/// Las prendas, en el orden fijo de desempate de ADR-16: `no_helmet`,
/// `no_vest`, `no_mask`, `no_coat` (y `person` al final, ver
/// `evaluation_classes`). `violations` sigue este mismo orden.
pub const GARMENTS: [Garment; 4] = [
    Garment {
        name: "helmet",
        positive: EntityClass::Helmet,
        negative: EntityClass::NoHelmet,
    },
    Garment {
        name: "vest",
        positive: EntityClass::Vest,
        negative: EntityClass::NoVest,
    },
    Garment {
        name: "mask",
        positive: EntityClass::Mask,
        negative: EntityClass::NoMask,
    },
    Garment {
        name: "coat",
        positive: EntityClass::Coat,
        negative: EntityClass::NoCoat,
    },
];

/// Estado de una prenda en una persona.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PpeStatus {
    Present,
    Missing,
    /// No se la vio (o se la vio hace mas de `PPE_HOLD_MS`). No es una falta:
    /// no dispara ninguna regla.
    Unknown,
}

impl PpeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PpeStatus::Present => "present",
            PpeStatus::Missing => "missing",
            PpeStatus::Unknown => "unknown",
        }
    }
}

/// Que pasa con una deteccion del cuadro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// Una persona, con lo que el cuadro dice de cada prenda de `GARMENTS`
    /// (`None` si no hay ninguna caja asignada a esa prenda).
    Person([Option<PpeStatus>; GARMENT_COUNT]),
    /// Una caja negativa que no se asigno a ninguna persona: sigue siendo una
    /// entidad propia, porque una falta no puede desaparecer si el modelo
    /// pierde a la persona (ADR-16, decision 3).
    Loose,
    /// Una caja de prenda asignada a una persona: no es una entidad.
    Assigned,
    /// Una caja positiva sin persona: no hay regla que la use.
    Ignored,
    /// Cualquier otra clase (`EntityClass::from_name` no la conoce).
    Other,
}

/// La prenda de una clase y si es la caja negativa, o `None` si la clase no
/// es una prenda.
fn garment_of(class: EntityClass) -> Option<(usize, bool)> {
    GARMENTS.iter().enumerate().find_map(|(index, garment)| {
        if class == garment.positive {
            Some((index, false))
        } else if class == garment.negative {
            Some((index, true))
        } else {
            None
        }
    })
}

fn area(b: &[f64; 4]) -> f64 {
    ((b[2] - b[0]) * (b[3] - b[1])).max(0.0)
}

fn intersection_area(a: &[f64; 4], b: &[f64; 4]) -> f64 {
    let width = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let height = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    width * height
}

/// La persona a la que se le asigna `garment_box`: la que contiene la mayor
/// fraccion de su area, si llega a `PPE_MIN_OVERLAP`. En empate gana la de
/// caja mas chica (la que la ajusta mas) y, si tambien empatan, la primera del
/// cuadro. Se compara en pixeles del cuadro, antes de la homografia.
fn owner_of(garment_box: &[f64; 4], people: &[usize], detections: &[Detection]) -> Option<usize> {
    let garment_area = area(garment_box);
    // Una caja sin area no tiene fraccion: no se le puede asignar a nadie.
    if garment_area.is_nan() || garment_area <= 0.0 {
        return None;
    }

    let mut best: Option<(usize, f64, f64)> = None;
    for &person in people {
        let person_box = &detections[person].bbox;
        let fraction = intersection_area(garment_box, person_box) / garment_area;
        if fraction.is_nan() || fraction < PPE_MIN_OVERLAP {
            continue;
        }
        let person_area = area(person_box);
        let better = match best {
            None => true,
            Some((_, best_fraction, best_area)) => {
                fraction > best_fraction + FRACTION_EPSILON
                    || ((fraction - best_fraction).abs() <= FRACTION_EPSILON
                        && person_area < best_area)
            }
        };
        if better {
            best = Some((person, fraction, person_area));
        }
    }
    best.map(|(person, _, _)| person)
}

/// `true` si dos cajas miran el mismo objeto: su interseccion sobre la union
/// llega a `PPE_MIN_OVERLAP`. Una mascarilla de la cara de A y un `no_mask`
/// grande de B se tocan, pero no son lo mismo.
fn same_object(a: &Detection, b: &Detection) -> bool {
    let inter = intersection_area(&a.bbox, &b.bbox);
    let union = area(&a.bbox) + area(&b.bbox) - inter;
    union > 0.0 && inter / union >= PPE_MIN_OVERLAP
}

/// Asocia las cajas de prenda de un cuadro con sus personas y devuelve un
/// `Role` por deteccion, en el mismo orden que `detections`.
///
/// Si a una persona se le asignan una caja positiva y una negativa de la
/// misma prenda sobre el mismo objeto (se superponen al menos `PPE_MIN_OVERLAP`
/// de la union), gana la de mayor confianza; con la misma confianza gana la
/// negativa, que es el lado seguro. Si no son el mismo objeto, no compiten y
/// la falta gana.
pub fn associate(detections: &[Detection]) -> Vec<Role> {
    let people: Vec<usize> = detections
        .iter()
        .enumerate()
        .filter(|(_, d)| d.class_name == "person")
        .map(|(index, _)| index)
        .collect();

    let mut roles: Vec<Role> = detections
        .iter()
        .map(|d| {
            if d.class_name == "person" {
                Role::Person([None; GARMENT_COUNT])
            } else if EntityClass::from_name(&d.class_name).is_some() {
                // Se decide abajo: toda clase que no es persona ni prenda
                // queda como esta.
                Role::Ignored
            } else {
                Role::Other
            }
        })
        .collect();

    // Cajas asignadas por (persona, prenda): indice de la deteccion y si es
    // negativa.
    let mut assigned: std::collections::HashMap<(usize, usize), Vec<(usize, bool)>> =
        std::collections::HashMap::new();

    for (index, detection) in detections.iter().enumerate() {
        let Some((garment, negative)) =
            EntityClass::from_name(&detection.class_name).and_then(garment_of)
        else {
            continue;
        };
        match owner_of(&detection.bbox, &people, detections) {
            Some(person) => {
                roles[index] = Role::Assigned;
                assigned
                    .entry((person, garment))
                    .or_default()
                    .push((index, negative));
            }
            None if negative => roles[index] = Role::Loose,
            None => roles[index] = Role::Ignored,
        }
    }

    for ((person, garment), boxes) in assigned {
        // Una falta sigue en pie salvo que una caja positiva *del mismo
        // objeto* la gane. Una positiva que cayo en esta persona por el
        // desempate de caja chica pero mira otra cara no compite: la falta
        // deducida entra sola (ADR-16, decision 3 y enmienda).
        let missing = boxes.iter().any(|&(negative_index, negative)| {
            negative
                && !boxes.iter().any(|&(positive_index, other_negative)| {
                    !other_negative
                        && same_object(&detections[positive_index], &detections[negative_index])
                        && detections[positive_index].confidence
                            > detections[negative_index].confidence
                })
        });
        if let Role::Person(observed) = &mut roles[person] {
            observed[garment] = Some(if missing {
                PpeStatus::Missing
            } else {
                PpeStatus::Present
            });
        }
    }
    roles
}

/// Lo ultimo que se vio de cada prenda de una persona, con la hora.
#[derive(Debug, Clone, Default)]
pub struct PpeMemory {
    last: [Option<(PpeStatus, u64)>; GARMENT_COUNT],
}

impl PpeMemory {
    /// Anota lo que el cuadro de `now_ms` dice de una prenda. `Unknown` no es
    /// una observacion y se ignora.
    pub fn observe(&mut self, garment: usize, status: PpeStatus, now_ms: u64) {
        if status != PpeStatus::Unknown {
            self.last[garment] = Some((status, now_ms));
        }
    }

    /// El estado de una prenda a la hora `now_ms`: el ultimo visto si fue hace
    /// `PPE_HOLD_MS` o menos, y `Unknown` si no.
    pub fn status(&self, garment: usize, now_ms: u64) -> PpeStatus {
        match self.last[garment] {
            Some((status, seen_ms)) if now_ms.saturating_sub(seen_ms) <= PPE_HOLD_MS => status,
            _ => PpeStatus::Unknown,
        }
    }

    pub fn statuses(&self, now_ms: u64) -> [PpeStatus; GARMENT_COUNT] {
        std::array::from_fn(|garment| self.status(garment, now_ms))
    }
}

/// Las clases que se evaluan para una persona en un cuadro, en el orden fijo
/// de desempate: la falta de cada prenda `Missing`, y `person` al final.
pub fn evaluation_classes(statuses: &[PpeStatus; GARMENT_COUNT]) -> Vec<EntityClass> {
    let mut classes: Vec<EntityClass> = GARMENTS
        .iter()
        .zip(statuses)
        .filter(|(_, status)| **status == PpeStatus::Missing)
        .map(|(garment, _)| garment.negative)
        .collect();
    classes.push(EntityClass::Person);
    classes
}

/// `true` si la clase es la caja negativa de alguna prenda: es una falta y va
/// en `violations`.
pub fn is_violation(class: EntityClass) -> bool {
    matches!(garment_of(class), Some((_, true)))
}

/// Posicion de una falta en el orden fijo, para ordenar `violations` cuando
/// se acumulan. Una clase desconocida va al final.
pub fn violation_rank(name: &str) -> usize {
    GARMENTS
        .iter()
        .position(|garment| garment.negative.as_str() == name)
        .unwrap_or(GARMENT_COUNT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELMET: usize = 0;
    const VEST: usize = 1;
    const MASK: usize = 2;
    const COAT: usize = 3;

    fn det(track_id: u64, class: &str, confidence: f32, bbox: [f64; 4]) -> Detection {
        Detection {
            track_id,
            class_id: 0,
            class_name: class.to_string(),
            confidence,
            bbox,
        }
    }

    const PERSON: [f64; 4] = [100.0, 100.0, 300.0, 500.0];
    const HEAD: [f64; 4] = [150.0, 100.0, 250.0, 180.0];
    const TORSO: [f64; 4] = [120.0, 200.0, 280.0, 350.0];

    fn observed(role: &Role) -> [Option<PpeStatus>; GARMENT_COUNT] {
        match role {
            Role::Person(observed) => *observed,
            other => panic!("se esperaba una persona: {other:?}"),
        }
    }

    #[test]
    fn a_box_inside_a_person_is_assigned_to_her() {
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "no_helmet", 0.8, HEAD),
            det(3, "vest", 0.8, TORSO),
        ]);

        assert_eq!(roles[1], Role::Assigned);
        assert_eq!(roles[2], Role::Assigned);
        let seen = observed(&roles[0]);
        assert_eq!(seen[HELMET], Some(PpeStatus::Missing));
        assert_eq!(seen[VEST], Some(PpeStatus::Present));
        assert_eq!(seen[MASK], None);
        assert_eq!(seen[COAT], None);
    }

    #[test]
    fn a_box_between_two_people_goes_to_the_one_with_the_larger_fraction() {
        // La caja mide 100 de ancho: 70 caen en la persona A y 30 en la B.
        let a = [0.0, 0.0, 200.0, 400.0];
        let b = [170.0, 0.0, 400.0, 400.0];
        let head = [130.0, 10.0, 230.0, 90.0];
        let roles = associate(&[
            det(1, "person", 0.9, a),
            det(2, "person", 0.9, b),
            det(3, "no_helmet", 0.8, head),
        ]);

        assert_eq!(roles[2], Role::Assigned);
        assert_eq!(observed(&roles[0])[HELMET], Some(PpeStatus::Missing));
        assert_eq!(observed(&roles[1])[HELMET], None);
    }

    #[test]
    fn on_equal_fraction_the_smaller_person_box_wins() {
        // La caja cae entera en las dos: fraccion 1 en ambas. Gana la chica,
        // en cualquier orden de aparicion.
        let big = [0.0, 0.0, 500.0, 600.0];
        let small = [100.0, 100.0, 300.0, 500.0];
        for people in [[big, small], [small, big]] {
            let roles = associate(&[
                det(1, "person", 0.9, people[0]),
                det(2, "person", 0.9, people[1]),
                det(3, "no_vest", 0.8, TORSO),
            ]);
            let small_index = if people[0] == small { 0 } else { 1 };
            let big_index = 1 - small_index;
            assert_eq!(
                observed(&roles[small_index])[VEST],
                Some(PpeStatus::Missing)
            );
            assert_eq!(observed(&roles[big_index])[VEST], None);
        }
    }

    #[test]
    fn a_fraction_of_0_49_is_not_assigned_and_0_5_is() {
        let person = [0.0, 0.0, 100.0, 100.0];
        // Caja de 100 x 100: 49 px de ancho dentro de la persona, o 50.
        let under = [51.0, 0.0, 151.0, 100.0];
        let exact = [50.0, 0.0, 150.0, 100.0];

        let roles = associate(&[
            det(1, "person", 0.9, person),
            det(2, "no_helmet", 0.8, under),
        ]);
        assert_eq!(roles[1], Role::Loose);
        assert_eq!(observed(&roles[0])[HELMET], None);

        let roles = associate(&[
            det(1, "person", 0.9, person),
            det(2, "no_helmet", 0.8, exact),
        ]);
        assert_eq!(roles[1], Role::Assigned);
        assert_eq!(observed(&roles[0])[HELMET], Some(PpeStatus::Missing));
    }

    #[test]
    fn helmet_and_no_helmet_together_the_higher_confidence_wins() {
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "helmet", 0.60, HEAD),
            det(3, "no_helmet", 0.85, HEAD),
        ]);
        assert_eq!(observed(&roles[0])[HELMET], Some(PpeStatus::Missing));

        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "helmet", 0.85, HEAD),
            det(3, "no_helmet", 0.60, HEAD),
        ]);
        assert_eq!(observed(&roles[0])[HELMET], Some(PpeStatus::Present));
        // Las dos cajas se consumen: ninguna queda como entidad.
        assert_eq!(roles[1], Role::Assigned);
        assert_eq!(roles[2], Role::Assigned);
    }

    #[test]
    fn with_the_same_confidence_the_missing_box_wins() {
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "helmet", 0.7, HEAD),
            det(3, "no_helmet", 0.7, HEAD),
        ]);
        assert_eq!(observed(&roles[0])[HELMET], Some(PpeStatus::Missing));
    }

    #[test]
    fn a_loose_negative_stays_an_entity_and_a_loose_positive_is_ignored() {
        let far = [900.0, 100.0, 1000.0, 180.0];
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "no_helmet", 0.8, far),
            det(3, "helmet", 0.8, far),
            det(4, "no_vest", 0.8, far),
            det(5, "mask", 0.8, far),
        ]);

        assert_eq!(roles[1], Role::Loose);
        assert_eq!(roles[2], Role::Ignored);
        assert_eq!(roles[3], Role::Loose);
        assert_eq!(roles[4], Role::Ignored);
        assert_eq!(observed(&roles[0]), [None; GARMENT_COUNT]);
    }

    #[test]
    fn a_negative_with_no_people_in_the_frame_is_loose() {
        let roles = associate(&[det(1, "no_helmet", 0.8, HEAD)]);
        assert_eq!(roles, vec![Role::Loose]);
    }

    #[test]
    fn a_box_without_area_is_never_assigned() {
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "no_helmet", 0.8, [200.0, 100.0, 200.0, 100.0]),
        ]);
        assert_eq!(roles[1], Role::Loose);
    }

    #[test]
    fn an_unknown_class_is_other() {
        let roles = associate(&[det(1, "gloves", 0.8, HEAD)]);
        assert_eq!(roles, vec![Role::Other]);
    }

    #[test]
    fn a_deduced_negative_with_the_persons_own_box_is_assigned_to_her() {
        // VIS-01 manda `no_mask` con la caja de la persona (fraccion 1).
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2_000_001, "no_mask", 0.9, PERSON),
        ]);
        assert_eq!(roles[1], Role::Assigned);
        assert_eq!(observed(&roles[0])[MASK], Some(PpeStatus::Missing));
    }

    #[test]
    fn a_deduced_negative_goes_to_the_identical_person_even_with_another_one_on_top() {
        // Otra persona, mas grande, tambien la contiene entera: gana la
        // identica, que es la mas chica.
        let bigger = [50.0, 50.0, 400.0, 600.0];
        for people in [[PERSON, bigger], [bigger, PERSON]] {
            let roles = associate(&[
                det(1, "person", 0.9, people[0]),
                det(2, "person", 0.9, people[1]),
                det(3_000_001, "no_coat", 0.9, PERSON),
            ]);
            let own = if people[0] == PERSON { 0 } else { 1 };
            assert_eq!(observed(&roles[own])[COAT], Some(PpeStatus::Missing));
            assert_eq!(observed(&roles[1 - own])[COAT], None);
        }
    }

    #[test]
    fn mask_and_coat_assigned_are_not_entities() {
        let roles = associate(&[
            det(1, "person", 0.9, PERSON),
            det(2, "mask", 0.9, HEAD),
            det(3, "coat", 0.9, TORSO),
        ]);
        assert_eq!(roles[1], Role::Assigned);
        assert_eq!(roles[2], Role::Assigned);
        let seen = observed(&roles[0]);
        assert_eq!(seen[MASK], Some(PpeStatus::Present));
        assert_eq!(seen[COAT], Some(PpeStatus::Present));
    }

    #[test]
    fn the_garment_table_has_the_four_rows_of_the_amendment() {
        let rows: Vec<(&str, &str, &str)> = GARMENTS
            .iter()
            .map(|g| (g.name, g.positive.as_str(), g.negative.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("helmet", "helmet", "no_helmet"),
                ("vest", "vest", "no_vest"),
                ("mask", "mask", "no_mask"),
                ("coat", "coat", "no_coat"),
            ]
        );
    }

    #[test]
    fn missing_is_held_for_a_second_and_then_becomes_unknown() {
        let mut memory = PpeMemory::default();
        memory.observe(HELMET, PpeStatus::Missing, 5_000);

        assert_eq!(memory.status(HELMET, 5_000), PpeStatus::Missing);
        assert_eq!(memory.status(HELMET, 5_999), PpeStatus::Missing);
        assert_eq!(memory.status(HELMET, 6_001), PpeStatus::Unknown);
        // Las demas prendas nunca se vieron.
        assert_eq!(memory.status(VEST, 5_000), PpeStatus::Unknown);
    }

    #[test]
    fn present_is_held_too_and_a_new_observation_renews_it() {
        let mut memory = PpeMemory::default();
        memory.observe(VEST, PpeStatus::Present, 0);
        assert_eq!(memory.status(VEST, 999), PpeStatus::Present);
        assert_eq!(memory.status(VEST, 1_001), PpeStatus::Unknown);

        memory.observe(VEST, PpeStatus::Missing, 1_500);
        assert_eq!(memory.status(VEST, 2_400), PpeStatus::Missing);
    }

    #[test]
    fn unknown_is_not_a_violation() {
        let mut memory = PpeMemory::default();
        memory.observe(HELMET, PpeStatus::Missing, 0);

        let held = evaluation_classes(&memory.statuses(999));
        assert_eq!(held, vec![EntityClass::NoHelmet, EntityClass::Person]);

        let expired = evaluation_classes(&memory.statuses(1_001));
        assert_eq!(expired, vec![EntityClass::Person]);
    }

    #[test]
    fn the_evaluation_order_is_helmet_vest_mask_coat_then_person() {
        let all_missing = [PpeStatus::Missing; GARMENT_COUNT];
        assert_eq!(
            evaluation_classes(&all_missing),
            vec![
                EntityClass::NoHelmet,
                EntityClass::NoVest,
                EntityClass::NoMask,
                EntityClass::NoCoat,
                EntityClass::Person,
            ]
        );
    }

    #[test]
    fn violation_helpers_follow_the_table() {
        assert!(is_violation(EntityClass::NoMask));
        assert!(!is_violation(EntityClass::Mask));
        assert!(!is_violation(EntityClass::Person));
        assert!(violation_rank("no_helmet") < violation_rank("no_coat"));
        assert_eq!(violation_rank("person"), GARMENT_COUNT);
    }

    #[test]
    fn a_positive_of_another_person_does_not_cancel_the_assigned_missing() {
        // A adelante (caja grande) con mask en su cara; B detras (caja mas
        // chica) con no_mask de la caja de B. La cara de A cae entera en B.
        let a = [100.0, 300.0, 300.0, 800.0];
        let b = [120.0, 250.0, 280.0, 560.0];
        let face_a = [150.0, 300.0, 250.0, 380.0];
        let roles = associate(&[
            det(1, "person", 0.9, a),
            det(2, "person", 0.9, b),
            det(3, "mask", 0.95, face_a),
            det(4, "no_mask", 0.90, b),
        ]);
        assert_eq!(roles[2], Role::Assigned);
        assert_eq!(roles[3], Role::Assigned);
        assert_eq!(observed(&roles[1])[MASK], Some(PpeStatus::Missing));
    }

    #[test]
    fn a_helmet_on_another_head_does_not_cancel_a_no_helmet() {
        let a = [100.0, 300.0, 300.0, 800.0];
        let b = [120.0, 250.0, 280.0, 560.0];
        let head_a = [150.0, 300.0, 250.0, 380.0];
        let head_b = [160.0, 250.0, 240.0, 320.0];
        let roles = associate(&[
            det(1, "person", 0.9, a),
            det(2, "person", 0.9, b),
            det(3, "helmet", 0.95, head_b),
            det(4, "no_helmet", 0.80, head_a),
        ]);
        assert_eq!(observed(&roles[1])[HELMET], Some(PpeStatus::Missing));
    }
}
