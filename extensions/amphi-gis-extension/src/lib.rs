use amphi_sdk::prelude::*;

fn point(value: &str) -> Result<(Float8, Float8)> {
    let body = value.strip_prefix("POINT(").and_then(|value| value.strip_suffix(')'))
        .ok_or_else(|| Error::new("22P02", "invalid geo.point text"))?;
    let mut values = body.split_whitespace();
    let x = values.next().and_then(|value| value.parse().ok())
        .ok_or_else(|| Error::new("22P02", "invalid geo.point coordinates"))?;
    let y = values.next().and_then(|value| value.parse().ok())
        .ok_or_else(|| Error::new("22P02", "invalid geo.point coordinates"))?;
    if values.next().is_some() { return Err(Error::new("22P02", "invalid geo.point coordinates")); }
    Ok((x, y))
}

fn box2d(value: &str) -> Result<((Float8, Float8), (Float8, Float8))> {
    let body = value.strip_prefix("BOX(").and_then(|value| value.strip_suffix(')'))
        .ok_or_else(|| Error::new("22P02", "invalid geo.box text"))?;
    let (low, high) = body.split_once(',').ok_or_else(|| Error::new("22P02", "invalid geo.box bounds"))?;
    Ok((point(&format!("POINT({low})"))?, point(&format!("POINT({high})"))?))
}

amphi_function!(st_point, pub fn st_point(x: Float8, y: Float8) -> Text {
    if !x.is_finite() || !y.is_finite() { return Err(Error::new("22023", "coordinates must be finite")); }
    Ok(format!("POINT({x} {y})"))
});
amphi_function!(st_x, pub fn st_x(value: Text) -> Float8 { Ok(point(&value)?.0) });
amphi_function!(st_y, pub fn st_y(value: Text) -> Float8 { Ok(point(&value)?.1) });
amphi_function!(st_distance, pub fn st_distance(left: Text, right: Text) -> Float8 {
    let (ax, ay) = point(&left)?; let (bx, by) = point(&right)?;
    Ok((ax - bx).hypot(ay - by))
});
amphi_function!(st_astext, pub fn st_astext(value: Text) -> Text { Ok(value) });
amphi_function!(st_equals, pub fn st_equals(left: Text, right: Text) -> Bool {
    Ok(point(&left)? == point(&right)?)
});
amphi_function!(st_makebox, pub fn st_makebox(left: Text, right: Text) -> Text {
    let ((ax, ay), (bx, by)) = (point(&left)?, point(&right)?);
    Ok(format!("BOX({} {},{} {})", ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)))
});
amphi_function!(st_contains, pub fn st_contains(bounds: Text, value: Text) -> Bool {
    let ((minx, miny), (maxx, maxy)) = box2d(&bounds)?; let (x, y) = point(&value)?;
    Ok(minx <= x && x <= maxx && miny <= y && y <= maxy)
});
amphi_function!(st_intersects, pub fn st_intersects(left: Text, right: Text) -> Bool {
    let ((aminx, aminy), (amax, amaxy)) = box2d(&left)?; let ((bminx, bminy), (bmax, bmaxy)) = box2d(&right)?;
    Ok(aminx <= bmax && bminx <= amax && aminy <= bmaxy && bminy <= amaxy)
});
amphi_function!(point_left, pub fn point_left(left: Text, right: Text) -> Bool { Ok(point(&left)?.0 < point(&right)?.0) });
amphi_function!(point_right, pub fn point_right(left: Text, right: Text) -> Bool { Ok(point(&left)?.0 > point(&right)?.0) });

amphi_extension!(functions = [
    st_point::DEFINITION, st_x::DEFINITION, st_y::DEFINITION,
    st_distance::DEFINITION, st_astext::DEFINITION, st_equals::DEFINITION,
    st_makebox::DEFINITION, st_contains::DEFINITION, st_intersects::DEFINITION,
    point_left::DEFINITION, point_right::DEFINITION,
]);
