-- A sign of life of a node. Gives up others that are silent, and returns 0 when others have done that
-- with this one.
-- ARGV: node, what it says about itself, how many milliseconds a node can be silent, and 1 if this one
-- can tell that others are.
local node, about, max_silence, may_judge = unpack(ARGV)
if not is_known(node) then
  return 0
end
redis.call('ZADD', nodes, now(), node)
redis.call('SET', prefix .. ':about:' .. node, about, 'PX', max_silence * 2)
if may_judge == '1' then
  for _, other in ipairs(redis.call('ZRANGE', nodes, '-inf', now() - max_silence, 'BYSCORE')) do
    give_up(other, 0)
  end
end
return 1
