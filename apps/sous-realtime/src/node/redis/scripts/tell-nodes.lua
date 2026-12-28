-- Sends a message to every node. Returns their names, or none if some do not listen or are not back yet
-- since Redis has restarted. ARGV: message, and 1 if it is an order. Nodes see from the number of
-- orders that they have missed some.
if redis.call('EXISTS', prefix .. ':returning') == 1 then
  return {}
end
local listeners = redis.call('PUBLISH', prefix .. ':t:nodes', ARGV[1])
local names = redis.call('ZRANGE', nodes, 0, -1)
if listeners < #names then
  return {}
end
if ARGV[2] == '1' then
  redis.call('INCR', prefix .. ':orders')
end
return names
