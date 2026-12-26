#!/usr/bin/env python3
"""Writes SQL that loads Standby areas as shapes built from IEBC wards.

    python3 make_areas_sql.py WARDS_JSON [AREAS_JSON] [--active] > areas.sql
    psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f areas.sql

WARDS_JSON is the ward table from the kenya-buildings project
(data/wards.json: IEBC 2012 wards via OCHA/HDX, [lon, lat] rings).
AREAS_JSON (default: nairobi.json beside this script) names each area and the
wards or constituencies it is made of. PostGIS joins them into one shape and
trims it to reach_km around centre.

New areas are inactive unless --active is given, so drivers see none of them
until someone switches them on. Running it again replaces the shapes of areas
with the same name (any letter case) and leaves their id and active as they
are. Standard library only.
"""

import json
import os
import secrets
import sys
import time

CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"


def ulid() -> str:
    n = (int(time.time() * 1000) << 80) | secrets.randbits(80)
    return "".join(CROCKFORD[(n >> (5 * i)) & 31] for i in range(25, -1, -1))


def sql_text(s: str) -> str:
    return "'" + s.replace("'", "''") + "'"


def main() -> None:
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    active = "--active" in sys.argv[1:]
    if not args:
        sys.exit(__doc__)
    wards_doc = json.load(open(args[0], encoding="utf-8"))
    here = os.path.dirname(os.path.abspath(__file__))
    plan = json.load(open(args[1] if len(args) > 1 else os.path.join(here, "nairobi.json"), encoding="utf-8"))
    wards = wards_doc["wards"]
    by_key = {w["key"]: w for w in wards}

    rows = []
    for area in plan["areas"]:
        chosen = [by_key[k] for k in area.get("wards", [])]
        for county, constituency in area.get("constituencies", []):
            found = [w for w in wards if w["county"] == county and w["constituency"] == constituency]
            if not found:
                sys.exit(f"no wards for {county} / {constituency}")
            chosen += found
        if not chosen:
            sys.exit(f"area {area['name']} has no wards")
        shapes = ", ".join(
            sql_text(json.dumps({"type": "MultiPolygon", "coordinates": w["polygons"]}, separators=(",", ":")))
            for w in chosen
        )
        rows.append(f"({sql_text(ulid())}, {sql_text(area['name'])}, ARRAY[{shapes}])")

    lat, lon = plan["centre"]
    reach_m = int(plan["reach_km"] * 1000)
    out = sys.stdout
    out.write(f"-- Standby areas from {os.path.basename(args[0])} ({wards_doc.get('version', '?')}: {wards_doc.get('source', '?')}).\n")
    out.write(f"-- {len(rows)} areas, trimmed to {plan['reach_km']} km around {lat}, {lon}. New areas active: {str(active).lower()}.\n")
    out.write("BEGIN;\n\n")
    out.write("CREATE TEMP TABLE standby_area_load (id text, name text, shapes text[]) ON COMMIT DROP;\n\n")
    out.write("INSERT INTO standby_area_load VALUES\n" + ",\n".join(rows) + ";\n\n")
    out.write(f"""WITH reach AS (
    SELECT ST_Buffer(ST_SetSRID(ST_MakePoint({lon}, {lat}), 4326)::geography, {reach_m})::geometry AS g
), joined AS (
    -- ST_SetSRID again: ST_Union of an array drops it on some PostGIS builds.
    SELECT l.id, l.name, ST_Multi(ST_CollectionExtract(ST_MakeValid(ST_Intersection(
        ST_SetSRID(ST_Union(ARRAY(SELECT ST_MakeValid(ST_SetSRID(ST_GeomFromGeoJSON(s), 4326)) FROM unnest(l.shapes) s)), 4326),
        reach.g)), 3)) AS shape
    FROM standby_area_load l, reach
), placed AS (
    SELECT id, name, shape, ST_PointOnSurface(shape) AS p FROM joined WHERE NOT ST_IsEmpty(shape)
)
INSERT INTO standby_areas (id, name, lat, lon, radius_m, active, shape)
SELECT id, name, ST_Y(p), ST_X(p),
    LEAST(20000, GREATEST(200, CEIL(ST_Length(ST_LongestLine(p, shape)::geography))::int)),
    {str(active).upper()}, shape
FROM placed
ON CONFLICT ((lower(name))) DO UPDATE SET
    shape = EXCLUDED.shape, lat = EXCLUDED.lat, lon = EXCLUDED.lon,
    radius_m = EXCLUDED.radius_m, updated_at = NOW();

SELECT name, active, radius_m, round(ST_Area(shape::geography) / 1e6) AS km2
FROM standby_areas WHERE lower(name) IN (SELECT lower(name) FROM standby_area_load)
ORDER BY name;

COMMIT;
""")


if __name__ == "__main__":
    main()
