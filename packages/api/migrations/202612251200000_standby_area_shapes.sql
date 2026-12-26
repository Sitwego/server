-- Driver Standby: an area can be a drawn shape (a ward, or constituencies joined
-- together) instead of a circle. When `shape` is set it decides which pickups
-- the area covers; lat/lon then hold a point inside the shape and radius_m the
-- distance from it to the shape's farthest edge (capped), for display only.
-- Areas without a shape keep working as circles.
ALTER TABLE standby_areas
    ADD COLUMN shape geometry(MultiPolygon, 4326)
        CHECK (shape IS NULL OR ST_IsValid(shape));

CREATE INDEX standby_areas_shape_idx ON standby_areas USING gist (shape);
