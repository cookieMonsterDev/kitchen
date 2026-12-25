-- Sends a message to every node. Returns their names, or none if some do not listen.
-- ARGV: message.
local listeners = redis.call('PUBLISH', prefix .. ':t:nodes', ARGV[1])
local names = redis.call('ZRANGE', nodes, 0, -1)
return listeners >= #names and names or {}
