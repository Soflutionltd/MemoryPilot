-- The embedding model changed. Vectors of two models do not compare even at
-- the same size: the background embedder computes them all again.
UPDATE memories SET embedding = NULL WHERE embedding IS NOT NULL;
