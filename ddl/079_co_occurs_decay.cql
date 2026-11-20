-- Persist the decay anchor used by GraphClient; additive for existing edges.
ALTER TABLE co_occurs_with ADD last_decayed timestamp;
