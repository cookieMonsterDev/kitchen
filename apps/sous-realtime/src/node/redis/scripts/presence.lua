-- Returns what each node has written about the clients in a channel, as `lib/presence.lua` describes it.
-- The node that asks takes it apart, because Redis does nothing else meanwhile. After a node has lost
-- its connection for a moment, some clients can come twice. ARGV: channel.
local found, thing = {}, 'p:' .. ARGV[1]
for index, node in ipairs(nodes_of(thing)) do
  found[index] = redis.call('HVALS', part_of(thing, node))
end
return found
