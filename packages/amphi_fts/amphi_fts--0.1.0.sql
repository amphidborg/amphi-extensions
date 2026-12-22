CREATE FUNCTION fts_vector(text) RETURNS vector LANGUAGE c AS 'fts_vector';
CREATE FUNCTION fts_match(vector, text) RETURNS bool LANGUAGE c AS 'fts_match';
CREATE FUNCTION fts_rank(vector, text) RETURNS float8 LANGUAGE c AS 'fts_rank';
