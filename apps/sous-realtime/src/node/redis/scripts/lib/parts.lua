-- KEYS[1] is what all names begin with. The scripts find out the other names by themselves, so they do
-- not work with a cluster.
local prefix = KEYS[1]
local nodes = prefix .. ':nodes'
local gone = prefix .. ':gone'
local silent = prefix .. ':silent'

-- A node that others have given up is not in the list any more. It must not write, because nobody
-- would clear up after it.
local function is_known(node)
  return redis.call('ZSCORE', nodes, node) ~= false
end

-- A thing is what several nodes know something about, such as the presence of a channel. The part of
-- each node is a hash of its own, so that it can be removed when the node is gone.
local function part_of(thing, node)
  return prefix .. ':part:' .. node .. ':' .. thing
end

local function nodes_of(thing)
  return redis.call('SMEMBERS', prefix .. ':parts:' .. thing)
end

-- Whether another one of these nodes has this field for the thing.
local function is_elsewhere(nodes_there, thing, node, field)
  for _, other in ipairs(nodes_there) do
    if other ~= node and redis.call('HEXISTS', part_of(thing, other), field) == 1 then
      return true
    end
  end
  return false
end

local function set(thing, node, field, value)
  if redis.call('HSET', part_of(thing, node), field, value) == 0 then
    return false
  end
  redis.call('SADD', prefix .. ':parts:' .. thing, node)
  redis.call('SADD', prefix .. ':holds:' .. node, thing)
  return true
end

-- Returns the value that was there, or false.
local function unset(thing, node, field)
  local part = part_of(thing, node)
  local value = redis.call('HGET', part, field)
  if value then
    redis.call('HDEL', part, field)
    if redis.call('EXISTS', part) == 0 then
      redis.call('SREM', prefix .. ':parts:' .. thing, node)
      redis.call('SREM', prefix .. ':holds:' .. node, thing)
    end
  end
  return value
end

-- The start of the message says what the rest is.
local function send(topic, start, rest)
  redis.call('PUBLISH', prefix .. ':t:' .. topic, start .. rest)
end
