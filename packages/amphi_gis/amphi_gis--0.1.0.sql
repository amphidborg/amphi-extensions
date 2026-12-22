CREATE DOMAIN point AS text;
CREATE DOMAIN box AS text;

CREATE FUNCTION st_point(float8, float8) RETURNS text LANGUAGE c AS 'st_point';
CREATE FUNCTION st_x(text) RETURNS float8 LANGUAGE c AS 'st_x';
CREATE FUNCTION st_y(text) RETURNS float8 LANGUAGE c AS 'st_y';
CREATE FUNCTION st_distance(text, text) RETURNS float8 LANGUAGE c AS 'st_distance';
CREATE FUNCTION st_astext(text) RETURNS text LANGUAGE c AS 'st_astext';
CREATE FUNCTION st_equals(text, text) RETURNS bool LANGUAGE c AS 'st_equals';
CREATE FUNCTION st_makebox(text, text) RETURNS text LANGUAGE c AS 'st_makebox';
CREATE FUNCTION st_contains(text, text) RETURNS bool LANGUAGE c AS 'st_contains';
CREATE FUNCTION st_intersects(text, text) RETURNS bool LANGUAGE c AS 'st_intersects';
CREATE FUNCTION point_left(text, text) RETURNS bool LANGUAGE c AS 'point_left';
CREATE FUNCTION point_right(text, text) RETURNS bool LANGUAGE c AS 'point_right';
