-- A channel is occupied while a node has subscribers. Each says how many milliseconds the channel can
-- be empty before the backend learns about it.
local function set_occupied(channel, node, delay)
  local thing = 'o:' .. channel
  local was_there = is_there(thing)
  if delay then
    set(thing, node, 'delay', delay)
    if not was_there then
      check(thing, 0)
    end
  else
    delay = unset(thing, node, 'delay')
    if delay and not is_there(thing) then
      check(thing, delay)
    end
  end
end
