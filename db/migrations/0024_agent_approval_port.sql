-- The port of the agent's loopback listener (design 5.2, 6.3, ADR-578), sent at registration and
-- returned with an on-site approval token. Null for an agent that registered without one; the
-- server then takes the default port.
ALTER TABLE agents
    ADD COLUMN approval_port integer
        CONSTRAINT agents_approval_port_check CHECK (approval_port BETWEEN 1 AND 65535);
