-- Returns what others see of the clients in a channel. After a node has lost its connection for a
-- moment, some can come twice. ARGV: channel.
local found, thing = {}, 'p:' .. ARGV[1]
for _, node in ipairs(nodes_of(thing)) do
  for _, value in ipairs(redis.call('HVALS', part_of(thing, node))) do
    local len, rest = string.match(value, '^%d(%d+):(.*)$')
    found[#found + 1] = string.sub(rest, tonumber(len) + 1)
  end
end
return found
