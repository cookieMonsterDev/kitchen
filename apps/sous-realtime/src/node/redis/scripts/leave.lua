-- Gives up a node that stops. Others clear up after it when some time has passed, in which its clients
-- come back on other nodes. ARGV: node, that time in milliseconds.
redis.call('ZADD', nodes, 'XX', now(), ARGV[1])
give_up(ARGV[1], ARGV[2])
