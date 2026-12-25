-- Sends a node what goes on in a channel: nodes, fields and values in turn. It comes as a message, so
-- that it is in the right order with the changes. ARGV: channel, topic of the node, start of the message.
local found, thing = {}, 'a:' .. ARGV[1]
for _, node in ipairs(nodes_of(thing)) do
  local part = redis.call('HGETALL', part_of(thing, node))
  for index = 1, #part, 2 do
    found[#found + 1] = node
    found[#found + 1] = part[index]
    found[#found + 1] = part[index + 1]
  end
end
send(ARGV[2], ARGV[3], #found > 0 and cjson.encode(found) or '[]')
