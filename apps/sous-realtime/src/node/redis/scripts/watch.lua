-- Sends a node what watchers know about a user. It comes as a message, so that it is in the right
-- order with the changes. ARGV: user, topic of the node, start of the message.
send(ARGV[2], ARGV[3], redis.call('HGET', about(ARGV[1]), 'told') or ' ')
