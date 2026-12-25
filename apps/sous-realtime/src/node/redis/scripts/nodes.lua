-- Returns what the nodes say about themselves.
local found = {}
for _, node in ipairs(redis.call('ZRANGE', nodes, 0, -1)) do
  local about = redis.call('GET', prefix .. ':about:' .. node)
  if about then
    found[#found + 1] = about
  end
end
return found
