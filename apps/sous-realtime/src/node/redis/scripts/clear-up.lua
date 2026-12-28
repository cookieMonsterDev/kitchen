-- Removes a part of what a node has left behind, and tells the others like the node itself. Returns 1
-- while there is more. ARGV: node, statuses as JSON, 1 or 0 for whether the backend learns who is
-- online, how long nobody else does it, in milliseconds.
local node, names = ARGV[1], cjson.decode(ARGV[2])
local last_sign = tonumber(redis.call('HGET', silent, node) or now())

local left = 200
while left > 0 do
  local thing = redis.call('SRANDMEMBER', prefix .. ':holds:' .. node)
  if not thing then
    redis.call('ZREM', gone, node)
    redis.call('HDEL', silent, node)
    return 0
  end
  local kind, name = string.sub(thing, 1, 1), string.sub(thing, 3)
  local fields = redis.call('HRANDFIELD', part_of(thing, node), left)
  left = left - math.max(#fields, 1)
  if #fields == 0 then
    redis.call('SREM', prefix .. ':holds:' .. node, thing)
  elseif kind == 'p' then
    local nodes_there = nodes_of(thing)
    for _, client in ipairs(fields) do
      local announces, info = exit(name, node, client)
      if announces and not is_elsewhere(nodes_there, thing, node, client) then
        send('c:' .. name, 'l 0  ', info)
      end
    end
  elseif kind == 'a' then
    local changes = {}
    for _, field in ipairs(fields) do
      changes[#changes + 1] = field
      changes[#changes + 1] = ''
    end
    act(name, node, cjson.encode(changes))
  elseif kind == 's' then
    set_status(name, node, names, ARGV[3], '', '', math.floor(last_sign / 1000))
  elseif kind == 'o' then
    set_occupied(name, node)
  end
end
redis.call('ZADD', gone, 'XX', now() + ARGV[4], node)
return 1
