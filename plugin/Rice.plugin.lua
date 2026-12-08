local HttpService = game:GetService("HttpService")
local ScriptEditorService = game:GetService("ScriptEditorService")

local SERVER_URL = "http://127.0.0.1:37621"
local TOKEN = "PASTE_TOKEN_FROM_RICE"
local PLUGIN_ID = "rice-studio-plugin-v1"
local SNAPSHOT_CHUNK_SIZE = 40
local POLL_INTERVAL = 0.5

local toolbar = plugin:CreateToolbar("Rice")
local connectButton = toolbar:CreateButton(
	"RiceConnect",
	"Connect to the local Rice server",
	""
)

local propertyNames = {
	"Archivable",
	"Disabled",
	"RunContext",
	"Value",
	"Anchored",
	"CanCollide",
	"CanTouch",
	"CanQuery",
	"CastShadow",
	"Transparency",
	"Reflectance",
	"Color",
	"Size",
	"Position",
	"Orientation",
	"CFrame",
	"Material",
	"Shape",
	"Enabled",
	"ResetOnSpawn",
	"ClockTime",
	"Brightness",
	"GlobalShadows",
	"Ambient",
	"OutdoorAmbient",
	"DisplayOrder",
	"IgnoreGuiInset",
	"ZIndexBehavior",
	"Text",
	"TextColor3",
	"BackgroundColor3",
	"Visible",
	"LayoutOrder",
}

local ids = setmetatable({}, { __mode = "k" })
local observed = setmetatable({}, { __mode = "k" })
local observedProperties = setmetatable({}, { __mode = "k" })
local running = false

local function encodeValue(value)
	local kind = typeof(value)
	if kind == "string" or kind == "number" or kind == "boolean" then
		return value
	elseif kind == "Vector2" then
		return { __riceType = kind, x = value.X, y = value.Y }
	elseif kind == "Vector3" then
		return { __riceType = kind, x = value.X, y = value.Y, z = value.Z }
	elseif kind == "Color3" then
		return { __riceType = kind, r = value.R, g = value.G, b = value.B }
	elseif kind == "UDim" then
		return { __riceType = kind, scale = value.Scale, offset = value.Offset }
	elseif kind == "UDim2" then
		return {
			__riceType = kind,
			xScale = value.X.Scale,
			xOffset = value.X.Offset,
			yScale = value.Y.Scale,
			yOffset = value.Y.Offset,
		}
	elseif kind == "CFrame" then
		return { __riceType = kind, components = { value:GetComponents() } }
	elseif kind == "BrickColor" then
		return { __riceType = kind, name = value.Name, number = value.Number }
	elseif kind == "EnumItem" then
		return {
			__riceType = kind,
			enum = tostring(value.EnumType):gsub("^Enum%.", ""),
			name = value.Name,
			number = value.Value,
		}
	end
	return nil
end

local function enumForProperty(propertyName)
	local propertyEnums = {
		Material = "Material",
		Shape = "PartType",
		RunContext = "RunContext",
		TopSurface = "SurfaceType",
		BottomSurface = "SurfaceType",
		Font = "Font",
		ZIndexBehavior = "ZIndexBehavior",
		TextTruncate = "TextTruncate",
		TextXAlignment = "TextXAlignment",
		TextYAlignment = "TextYAlignment",
	}
	return propertyEnums[propertyName]
end

local function isColorProperty(propertyName, className)
	return propertyName == "Color"
		or propertyName == "Ambient"
		or propertyName == "OutdoorAmbient"
		or propertyName == "TextColor3"
		or propertyName == "BackgroundColor3"
		or propertyName == "BorderColor3"
		or propertyName == "ImageColor3"
		or (propertyName == "Value" and className == "Color3Value")
end

local function decodeValue(value, propertyName, className)
	if type(value) ~= "table" or value.__riceType == nil then
		if type(value) == "table" and value.Enum ~= nil then
			local enumName = enumForProperty(propertyName)
			local enumType = enumName and Enum[enumName]
			if enumType ~= nil then
				for _, item in ipairs(enumType:GetEnumItems()) do
					if item.Value == value.Enum then
						return item
					end
				end
			end
		elseif type(value) == "table" and value.BrickColor ~= nil then
			return BrickColor.new(value.BrickColor)
		elseif type(value) == "table" and #value == 12 and propertyName == "CFrame" then
			return CFrame.new(table.unpack(value))
		elseif type(value) == "table" and #value == 4 then
			return UDim2.new(value[1], value[2], value[3], value[4])
		elseif type(value) == "table" and #value == 3 then
			if isColorProperty(propertyName, className) then
				return Color3.new(value[1], value[2], value[3])
			end
			return Vector3.new(value[1], value[2], value[3])
		elseif type(value) == "table" and #value == 2 then
			if propertyName == "Padding" or propertyName == "CornerRadius" then
				return UDim.new(value[1], value[2])
			end
			return Vector2.new(value[1], value[2])
		end
		return value
	end
	local kind = value.__riceType
	if kind == "Vector2" then
		return Vector2.new(value.x, value.y)
	elseif kind == "Vector3" then
		return Vector3.new(value.x, value.y, value.z)
	elseif kind == "Color3" then
		return Color3.new(value.r, value.g, value.b)
	elseif kind == "UDim" then
		return UDim.new(value.scale, value.offset)
	elseif kind == "UDim2" then
		return UDim2.new(value.xScale, value.xOffset, value.yScale, value.yOffset)
	elseif kind == "CFrame" then
		return CFrame.new(table.unpack(value.components))
	elseif kind == "BrickColor" then
		return BrickColor.new(value.number or value.name)
	elseif kind == "EnumItem" then
		local enumType = Enum[value.enum]
		if enumType == nil then
			error("unknown Enum type " .. tostring(value.enum))
		end
		if value.name ~= nil then
			return enumType[value.name]
		end
		for _, item in ipairs(enumType:GetEnumItems()) do
			if item.Value == value.number then
				return item
			end
		end
		error("unknown enum value " .. tostring(value.number))
	end
	return value
end

local function request(method, path, body)
	local response = HttpService:RequestAsync({
		Url = SERVER_URL .. path,
		Method = method,
		Headers = {
			["Content-Type"] = "application/json",
			["Authorization"] = "Bearer " .. TOKEN,
		},
		Body = body and HttpService:JSONEncode(body) or nil,
	})
	if not response.Success then
		error(("Rice HTTP %d: %s"):format(response.StatusCode, response.Body))
	end
	if response.Body == "" then
		return {}
	end
	return HttpService:JSONDecode(response.Body)
end

local function instanceId(instance)
	local id = ids[instance]
	if id == nil then
		id = HttpService:GenerateGUID(false)
		ids[instance] = id
	end
	return id
end

local function observe(instance)
	if observed[instance] then
		return
	end
	observed[instance] = true
	observedProperties[instance] = {}
	instance.Changed:Connect(function(propertyName)
		if type(propertyName) ~= "string" then
			return
		end
		local ok, value = pcall(function()
			return instance[propertyName]
		end)
		if ok then
			local encoded = encodeValue(value)
			if encoded ~= nil then
				observedProperties[instance][propertyName] = encoded
			end
		end
	end)
end

local function readSource(instance)
	if not instance:IsA("LuaSourceContainer") then
		return nil
	end
	local ok, source = pcall(function()
		return ScriptEditorService:GetEditorSource(instance)
	end)
	if not ok then
		ok, source = pcall(function()
			return instance.Source
		end)
	end
	if ok and type(source) == "string" then
		return source
	end
	error("could not read script source for " .. instance:GetFullName())
end

local function pathOf(instance)
	local path = {}
	local current = instance
	while current ~= nil and current ~= game do
		table.insert(path, 1, current.Name)
		current = current.Parent
	end
	if current ~= game then
		return nil
	end
	return path
end

local function capture(instance)
	observe(instance)
	local path = pathOf(instance)
	if path == nil then
		return nil
	end

	local properties = {}
	for _, propertyName in ipairs(propertyNames) do
		local ok, value = pcall(function()
			return instance[propertyName]
		end)
		if ok then
			local encoded = encodeValue(value)
			if encoded ~= nil then
				properties[propertyName] = encoded
			end
		end
	end
	for propertyName, value in pairs(observedProperties[instance]) do
		properties[propertyName] = value
	end

	return {
		id = instanceId(instance),
		path = path,
		className = instance.ClassName,
		properties = properties,
		source = readSource(instance),
	}
end

local function collect()
	local instances = {}
	local failures = {}
	local function visit(instance)
		local ok, snapshot = pcall(capture, instance)
		if ok and snapshot ~= nil then
			table.insert(instances, snapshot)
			local childrenOk, children = pcall(function()
				return instance:GetChildren()
			end)
			if childrenOk then
				for _, child in ipairs(children) do
					visit(child)
				end
			else
				table.insert(failures, tostring(children))
			end
		elseif not ok then
			table.insert(failures, tostring(snapshot))
		end
	end
	local childrenOk, children = pcall(function()
		return game:GetChildren()
	end)
	if childrenOk then
		for _, child in ipairs(children) do
			visit(child)
		end
	else
		table.insert(failures, tostring(children))
	end
	table.sort(instances, function(left, right)
		local leftPath = table.concat(left.path, "\0")
		local rightPath = table.concat(right.path, "\0")
		if leftPath == rightPath then
			return left.id < right.id
		end
		return leftPath < rightPath
	end)
	local byId = {}
	for _, instance in ipairs(instances) do
		byId[instance.id] = instance
	end
	return byId, instances, failures
end

local function collectChecked()
	local byId, instances, failures = collect()
	if #failures > 0 then
		error("incomplete Studio snapshot: " .. table.concat(failures, "; "))
	end
	return byId, instances
end

local function stableValue(value)
	if type(value) ~= "table" then
		return HttpService:JSONEncode(value)
	end
	local keys = {}
	for key in pairs(value) do
		table.insert(keys, key)
	end
	table.sort(keys, function(left, right)
		return tostring(left) < tostring(right)
	end)
	local parts = {}
	for _, key in ipairs(keys) do
		table.insert(parts, HttpService:JSONEncode(tostring(key)) .. ":" .. stableValue(value[key]))
	end
	return "{" .. table.concat(parts, ",") .. "}"
end

local function diff(previous, current)
	local changes = {}
	for id, old in pairs(previous) do
		if current[id] == nil then
			table.insert(changes, { action = "delete", id = id, path = old.path })
		end
	end
	for id, instance in pairs(current) do
		local old = previous[id]
		if old == nil or stableValue(old) ~= stableValue(instance) then
			table.insert(changes, { action = "upsert", instance = instance })
		end
	end
	table.sort(changes, function(left, right)
		local leftPath = left.instance and table.concat(left.instance.path, "\0") or table.concat(left.path, "\0")
		local rightPath = right.instance and table.concat(right.instance.path, "\0") or table.concat(right.path, "\0")
		return leftPath < rightPath
	end)
	return changes
end

local function resolvePath(path)
	if #path == 0 then
		return nil
	end
	local current = game:FindFirstChild(path[1])
	if current == nil then
		local ok, service = pcall(function()
			return game:GetService(path[1])
		end)
		if ok then
			current = service
		end
	end
	for index = 2, #path do
		if current == nil then
			return nil
		end
		current = current:FindFirstChild(path[index])
	end
	return current
end

local function ensureParent(path)
	if #path == 1 then
		return game
	end
	local current = game:FindFirstChild(path[1])
	if current == nil then
		local ok, service = pcall(function()
			return game:GetService(path[1])
		end)
		if not ok then
			error("cannot resolve DataModel service " .. path[1])
		end
		current = service
	end
	for index = 2, #path - 1 do
		local child = current:FindFirstChild(path[index])
		if child == nil then
			child = Instance.new("Folder")
			child.Name = path[index]
			child.Parent = current
		end
		current = child
	end
	return current
end

local function setSource(instance, source)
	local ok, err = pcall(function()
		ScriptEditorService:UpdateSourceAsync(instance, function()
			return source
		end)
	end)
	if not ok then
		ok, err = pcall(function()
			instance.Source = source
		end)
	end
	if not ok then
		error("could not update script source: " .. tostring(err))
	end
end

local function apply(operation)
	local path = operation.path
	if operation.action == "delete" then
		local existing = resolvePath(path)
		if existing ~= nil then
			existing:Destroy()
		end
		return
	end
	if operation.action ~= "upsert" then
		error("unknown filesystem operation " .. tostring(operation.action))
	end

	local className = operation.className
	local existing = resolvePath(path)
	if existing ~= nil and existing.ClassName ~= className then
		existing:Destroy()
		existing = nil
	end
	if existing == nil then
		local ok, instanceOrError = pcall(Instance.new, className)
		if not ok then
			error("cannot create " .. tostring(className) .. ": " .. tostring(instanceOrError))
		end
		existing = instanceOrError
		existing.Name = path[#path]
		existing.Parent = ensureParent(path)
	end

	for propertyName, encoded in pairs(operation.properties or {}) do
		if propertyName ~= "Name" and propertyName ~= "Parent" then
			local value = decodeValue(encoded, propertyName, className)
			local ok, err = pcall(function()
				existing[propertyName] = value
			end)
			if not ok then
				error(("cannot set %s.%s: %s"):format(className, propertyName, tostring(err)))
			end
		end
	end
	if operation.source ~= nil then
		setSource(existing, operation.source)
	end
end

local function samePath(left, right)
	if #left ~= #right then
		return false
	end
	for index = 1, #left do
		if left[index] ~= right[index] then
			return false
		end
	end
	return true
end

local function canApplyWithoutOverwritingStudio(queued, current)
	local expected = queued.expected
	if expected ~= nil then
		local actual = current[expected.id]
		return actual ~= nil and stableValue(actual) == stableValue(expected)
	end
	for _, instance in pairs(current) do
		if samePath(instance.path, queued.operation.path) then
			return false
		end
	end
	return true
end

local function conflictingStudioChanges(operations, current)
	local changes = {}
	local added = {}
	local conflict = false
	for _, queued in ipairs(operations) do
		if not canApplyWithoutOverwritingStudio(queued, current) then
			conflict = true
			local expected = queued.expected
			if expected ~= nil then
				local actual = current[expected.id]
				if actual ~= nil and not added[actual.id] then
					table.insert(changes, { action = "upsert", instance = actual })
					added[actual.id] = true
				elseif actual == nil then
					table.insert(changes, {
						action = "delete",
						id = expected.id,
						path = expected.path,
					})
				end
			end
			for id, instance in pairs(current) do
				if samePath(instance.path, queued.operation.path) and not added[id] then
					table.insert(changes, { action = "upsert", instance = instance })
					added[id] = true
				end
			end
		end
	end
	return changes, conflict
end

local function postStudioChanges(sessionId, revision, changes)
	if #changes == 0 then
		return revision
	end
	revision += 1
	request("POST", "/api/v1/studio/changes", {
		sessionId = sessionId,
		pluginId = PLUGIN_ID,
		revision = revision,
		changes = changes,
	})
	return revision
end

local function chunksOf(instances, size)
	local chunks = {}
	for first = 1, #instances, size do
		local chunk = {}
		for index = first, math.min(first + size - 1, #instances) do
			table.insert(chunk, instances[index])
		end
		table.insert(chunks, chunk)
	end
	return chunks
end

local function connect()
	if TOKEN == "PASTE_TOKEN_FROM_RICE" then
		error("paste the token printed by `rice serve` into this plugin file")
	end

	local previous, instances = collectChecked()
	local chunks = chunksOf(instances, SNAPSHOT_CHUNK_SIZE)
	local connection = request("POST", "/api/v1/connect", {
		pluginId = PLUGIN_ID,
		chunks = #chunks,
	})
	for index, chunk in ipairs(chunks) do
		request("POST", "/api/v1/snapshot", {
			sessionId = connection.sessionId,
			index = index - 1,
			instances = chunk,
		})
	end
	local ready = request("POST", "/api/v1/ready", {
		sessionId = connection.sessionId,
	})
	local cursor = ready.cursor or 0
	local revision = 0
	print("Rice connected. Studio is authoritative for the initial sync.")

	while running do
		local current = collectChecked()
		local changes = diff(previous, current)
		if #changes > 0 then
			revision = postStudioChanges(connection.sessionId, revision, changes)
			previous = current
		end

		local response = request(
			"GET",
			("/api/v1/poll?session_id=%s&cursor=%d"):format(connection.sessionId, cursor)
		)
		if response.reset then
			error("Rice command history expired; reconnect the plugin to take a new Studio snapshot")
		end
		local beforeApply = collectChecked()
		local racedStudioChanges = diff(current, beforeApply)
		if #racedStudioChanges > 0 then
			revision = postStudioChanges(connection.sessionId, revision, racedStudioChanges)
			previous = beforeApply
		else
			local operations = response.operations or {}
			local studioChanges, conflict = conflictingStudioChanges(operations, beforeApply)
			if conflict then
				revision = postStudioChanges(connection.sessionId, revision, studioChanges)
				previous = beforeApply
			else
				for _, queued in ipairs(operations) do
					apply(queued.operation)
				end
				cursor = response.cursor or cursor
				previous = beforeApply
			end
		end
		task.wait(POLL_INTERVAL)
	end
end

connectButton.Click:Connect(function()
	if running then
		running = false
		connectButton:SetActive(false)
		print("Rice disconnected.")
		return
	end

	running = true
	connectButton:SetActive(true)
	task.spawn(function()
		local ok, err = pcall(connect)
		running = false
		connectButton:SetActive(false)
		if not ok then
			warn("Rice sync failed: " .. tostring(err))
		end
	end)
end)
