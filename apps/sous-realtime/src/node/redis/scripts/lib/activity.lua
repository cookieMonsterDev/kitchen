-- The activity in a channel has a field for each kind and actor, whose value is the entry in the feed.
-- Changes are fields and values in turn, as JSON, with an empty value for what has ended.
local function act(channel, node, changes)
  local thing = 'a:' .. channel
  for index = 1, #changes, 2 do
    if changes[index + 1] == '' then
      unset(thing, node, changes[index])
    else
      set(thing, node, changes[index], changes[index + 1])
    end
  end
  send('c:activity:' .. channel, 'a 0 ' .. node .. ' ', cjson.encode(changes))
end
