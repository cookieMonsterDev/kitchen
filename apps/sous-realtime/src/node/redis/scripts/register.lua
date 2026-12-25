-- Registers a node, and gives up its former selves, which soon ask themselves to be cleared up. Until
-- then others wait for this time in milliseconds. Returns the number of this run of Redis.
-- ARGV: ID that Redis has during this run, time, node, former selves.
if redis.call('GET', prefix .. ':run') ~= ARGV[1] then
  redis.call('SET', prefix .. ':run', ARGV[1])
  redis.call('INCR', prefix .. ':runs')
end
redis.call('ZADD', nodes, now(), ARGV[3])
for index = 4, #ARGV do
  give_up(ARGV[index], ARGV[2])
end
return tonumber(redis.call('GET', prefix .. ':runs'))
