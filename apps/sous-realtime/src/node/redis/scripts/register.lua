-- Registers a node, and gives up its former selves, which soon ask themselves to be cleared up. Until
-- then others wait for this time in milliseconds. Returns the number of this run of Redis, that of the
-- last order, and 1 if the others have counted on the node since its last session.
-- ARGV: ID that Redis has during this run, time, how long other nodes can need to come back, in
-- milliseconds, node, what it was in its last session, or nothing, and all former selves.
local run, move_time, return_time, node, last_self = unpack(ARGV)
if redis.call('GET', prefix .. ':run') ~= run then
  redis.call('SET', prefix .. ':run', run)
  -- A counter would begin again when Redis has lost its data, and nodes would compare what they know
  -- from another run.
  redis.call('SET', prefix .. ':runs', now())
  if last_self ~= '' then
    -- The list of nodes can be lost, and this one is only the first to come back.
    redis.call('SET', prefix .. ':returning', '', 'PX', return_time)
  end
end
local was_there = last_self ~= '' and is_known(last_self)
redis.call('ZADD', nodes, now(), node)
for index = 6, #ARGV do
  give_up(ARGV[index], move_time)
end
return {
  tonumber(redis.call('GET', prefix .. ':runs')),
  tonumber(redis.call('GET', prefix .. ':orders') or 0),
  was_there and 1 or 0,
}
