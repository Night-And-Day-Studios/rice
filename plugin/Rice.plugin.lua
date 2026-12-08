local HttpService = game:GetService("HttpService")
local ScriptEditorService = game:GetService("ScriptEditorService")

local DEFAULT_URL = "http://127.0.0.1:34872"
local PUSH_DELAY = 0.2
local SOURCEMAP_DELAY = 0.5

local toolbar = plugin:CreateToolbar("Rice")
local toggleButton = toolbar:CreateButton("RiceSync", "Connect to the local Rice sync server", "")
toggleButton.ClickableWhenViewportHidden = true

local widgetInfo = DockWidgetPluginGuiInfo.new(
	Enum.InitialDockState.Float,
	false,
	false,
	360,
	190,
	320,
	170
)
local widget = plugin:CreateDockWidgetPluginGuiAsync("RiceSyncWidget", widgetInfo)
widget.Title = "Rice Sync"

local panel = Instance.new("Frame")
panel.Name = "Panel"
panel.Size = UDim2.fromScale(1, 1)
panel.BackgroundColor3 = Color3.fromRGB(35, 38, 45)
panel.BorderSizePixel = 0
panel.Parent = widget

local padding = Instance.new("UIPadding")
padding.PaddingTop = UDim.new(0, 14)
padding.PaddingBottom = UDim.new(0, 14)
padding.PaddingLeft = UDim.new(0, 14)
padding.PaddingRight = UDim.new(0, 14)
padding.Parent = panel

local title = Instance.new("TextLabel")
title.BackgroundTransparency = 1
title.Size = UDim2.new(1, 0, 0, 24)
title.Font = Enum.Font.BuilderSansBold
title.Text = "Rice Studio Sync"
title.TextColor3 = Color3.fromRGB(240, 242, 247)
title.TextSize = 17
title.TextXAlignment = Enum.TextXAlignment.Left
title.Parent = panel

local endpoint = Instance.new("TextBox")
endpoint.Name = "Endpoint"
endpoint.Position = UDim2.fromOffset(0, 38)
endpoint.Size = UDim2.new(1, 0, 0, 34)
endpoint.BackgroundColor3 = Color3.fromRGB(49, 54, 64)
endpoint.BorderSizePixel = 0
endpoint.ClearTextOnFocus = false
endpoint.Font = Enum.Font.BuilderSans
endpoint.PlaceholderText = "http://127.0.0.1:34872"
endpoint.Text = plugin:GetSetting("RiceSyncUrl") or DEFAULT_URL
endpoint.TextColor3 = Color3.fromRGB(240, 242, 247)
endpoint.TextSize = 14
endpoint.TextXAlignment = Enum.TextXAlignment.Left
endpoint.Parent = panel

local endpointPadding = Instance.new("UIPadding")
endpointPadding.PaddingLeft = UDim.new(0, 10)
endpointPadding.PaddingRight = UDim.new(0, 10)
endpointPadding.Parent = endpoint

local connectButton = Instance.new("TextButton")
connectButton.Name = "Connect"
connectButton.Position = UDim2.fromOffset(0, 82)
connectButton.Size = UDim2.new(0, 112, 0, 34)
connectButton.BackgroundColor3 = Color3.fromRGB(52, 126, 87)
connectButton.BorderSizePixel = 0
connectButton.Font = Enum.Font.BuilderSansBold
connectButton.Text = "Connect"
connectButton.TextColor3 = Color3.new(1, 1, 1)
connectButton.TextSize = 14
connectButton.Parent = panel

local status = Instance.new("TextLabel")
status.Name = "Status"
status.Position = UDim2.fromOffset(124, 82)
status.Size = UDim2.new(1, -124, 0, 34)
status.BackgroundTransparency = 1
status.Font = Enum.Font.BuilderSans
status.Text = "Not connected"
status.TextColor3 = Color3.fromRGB(170, 179, 194)
status.TextSize = 13
status.TextWrapped = true
status.TextXAlignment = Enum.TextXAlignment.Left
status.Parent = panel

local connected = false
local sequence = 0
local mounts = {}
local queuedChanges = {}
local sourceEchoes = setmetatable({}, { __mode = "k" })
local suppressedInstances = setmetatable({}, { __mode = "k" })
local watchedScripts = setmetatable({}, { __mode = "k" })
local connections = {}
local pushScheduled = false
local sourcemapScheduled = false
local connectionGeneration = 0
local scheduleSourcemap

local function setStatus(message, isError)
	status.Text = message
	status.TextColor3 = if isError
		then Color3.fromRGB(255, 139, 139)
		else Color3.fromRGB(170, 210, 183)
end

local function baseUrl()
	return string.gsub(endpoint.Text, "/+$", "")
end

local function request(method, path, body)
	local options = {
		Url = baseUrl() .. path,
		Method = method,
		Headers = {},
	}
	if body ~= nil then
		options.Headers["Content-Type"] = "application/json"
		options.Body = HttpService:JSONEncode(body)
	end

	local response = HttpService:RequestAsync(options)
	if not response.Success then
		error(string.format("HTTP %d: %s", response.StatusCode, response.StatusMessage))
	end
	return HttpService:JSONDecode(response.Body)
end

local function isScript(instance)
	return instance:IsA("Script") or instance:IsA("LocalScript") or instance:IsA("ModuleScript")
end

local function isProjectContainer(instance)
	if instance:IsA("Folder") then
		return true
	end

	return table.find({
		"StarterPlayerScripts",
		"StarterCharacterScripts",
		"StarterGear",
		"StarterPack",
		"StarterGui",
	}, instance.ClassName) ~= nil
end

local function kindFor(instance)
	if instance:IsA("Script") then
		return "server"
	elseif instance:IsA("LocalScript") then
		return "client"
	end
	return "module"
end

local function readSource(script)
	local ok, source = pcall(function()
		return ScriptEditorService:GetEditorSource(script)
	end)
	if ok then
		return source
	end
	return script.Source
end

local function pathFor(instance)
	local path = {}
	local current = instance
	while current and current ~= game do
		table.insert(path, 1, current.Name)
		current = current.Parent
	end
	if current ~= game then
		return nil
	end

	for _, mount in mounts do
		if #path >= #mount then
			local matches = true
			for index, segment in mount do
				if path[index] ~= segment then
					matches = false
					break
				end
			end
			if matches then
				return path
			end
		end
	end
	return nil
end

local function pathKey(path)
	return table.concat(path, "\0")
end

local function samePath(left, right)
	if #left ~= #right then
		return false
	end
	for index, segment in left do
		if segment ~= right[index] then
			return false
		end
	end
	return true
end

local function queueChange(change)
	if not connected then
		return
	end
	queuedChanges[pathKey(change.path)] = change
	if pushScheduled then
		return
	end

	pushScheduled = true
	task.delay(PUSH_DELAY, function()
		pushScheduled = false
		if not connected or next(queuedChanges) == nil then
			return
		end

		local batch = {}
		for _, queued in queuedChanges do
			table.insert(batch, queued)
		end
		local priority = { delete = 1, mkdir = 2, write = 3 }
		table.sort(batch, function(left, right)
			local leftPriority = priority[left.op] or 4
			local rightPriority = priority[right.op] or 4
			if leftPriority ~= rightPriority then
				return leftPriority < rightPriority
			end
			if left.op == "delete" then
				return #left.path > #right.path
			end
			return #left.path < #right.path
		end)
		table.clear(queuedChanges)
		local ok, result = pcall(function()
			return request("POST", "/push", { changes = batch })
		end)
		if not ok then
			for _, change in batch do
				local key = pathKey(change.path)
				if queuedChanges[key] == nil then
					queuedChanges[key] = change
				end
			end
			setStatus("Push failed: " .. tostring(result), true)
			task.delay(2, function()
				local pendingKey = next(queuedChanges)
				if connected and pendingKey then
					queueChange(queuedChanges[pendingKey])
				end
			end)
		elseif result.ok ~= true then
			for _, change in batch do
				local key = pathKey(change.path)
				if queuedChanges[key] == nil then
					queuedChanges[key] = change
				end
			end
			setStatus("Studio change rejected: " .. table.concat(result.errors or {}, "; "), true)
		else
			setStatus("Connected - changes sent")
			if scheduleSourcemap then
				scheduleSourcemap()
			end
		end
	end)
end

local function queueScriptAt(script, path, forceWrite)
	local ok, source = pcall(readSource, script)
	if not ok then
		setStatus("Cannot read " .. script:GetFullName() .. ": " .. tostring(source), true)
		return
	end
	if not forceWrite and sourceEchoes[script] == source then
		sourceEchoes[script] = nil
		return
	end
	queueChange({
		op = "write",
		path = path,
		kind = kindFor(script),
		source = source,
	})
end

local function queueScript(script)
	local path = pathFor(script)
	if not path then
		return
	end
	queueScriptAt(script, path)
end

local trackedPaths = setmetatable({}, { __mode = "k" })
local watchedInstances = setmetatable({}, { __mode = "k" })
local watchInstance

local function syncRenamedSubtree(instance)
	local oldRoot = trackedPaths[instance]
	local newRoot = pathFor(instance)
	if not oldRoot or not newRoot or samePath(oldRoot, newRoot) then
		return
	end

	local affected = { instance }
	if instance:IsA("Folder") or isScript(instance) then
		for _, descendant in instance:GetDescendants() do
			table.insert(affected, descendant)
		end
	end

	for _, changedInstance in affected do
		local oldPath = trackedPaths[changedInstance]
		local newPath = pathFor(changedInstance)
		if not oldPath or not newPath then
			continue
		end

		queueChange({
			op = "delete",
			path = oldPath,
			kind = if changedInstance:IsA("Folder") then "folder" else kindFor(changedInstance),
		})
		trackedPaths[changedInstance] = newPath
		if changedInstance:IsA("Folder") then
			queueChange({ op = "mkdir", path = newPath, kind = "folder" })
		elseif isScript(changedInstance) then
			queueScriptAt(changedInstance, newPath, true)
		end
	end
end

local function watchScript(script)
	if watchedScripts[script] then
		return
	end
	watchedScripts[script] = true
	pcall(function()
		script:GetPropertyChangedSignal("Source"):Connect(function()
			if connected then
				queueScript(script)
			end
		end)
		script:GetPropertyChangedSignal("Name"):Connect(function()
			if connected then
				syncRenamedSubtree(script)
			end
		end)
	end)
end

watchInstance = function(instance)
	if watchedInstances[instance] then
		return
	end
	if not instance:IsA("Folder") and not isScript(instance) then
		return
	end
	watchedInstances[instance] = true
	trackedPaths[instance] = pathFor(instance)
	if isScript(instance) then
		watchScript(instance)
	elseif instance:IsA("Folder") then
		instance:GetPropertyChangedSignal("Name"):Connect(function()
			if connected then
				syncRenamedSubtree(instance)
			end
		end)
	end
end

local function findPath(path)
	if #path == 0 then
		return nil
	end
	local ok, current = pcall(function()
		return game:GetService(path[1])
	end)
	if not ok then
		return nil
	end
	for index = 2, #path do
		current = current:FindFirstChild(path[index])
		if not current then
			return nil
		end
	end
	return current
end

local function parentFor(path)
	if #path < 2 then
		error("Cannot create a DataModel root")
	end
	local ok, current = pcall(function()
		return game:GetService(path[1])
	end)
	if not ok then
		error("Unknown service: " .. tostring(path[1]))
	end

	for index = 2, #path do
		local child = current:FindFirstChild(path[index])
		if not child then
			child = Instance.new("Folder")
			child.Name = path[index]
			suppressedInstances[child] = true
			child.Parent = current
		end
		if index < #path and not isProjectContainer(child) then
			error(path[index] .. " cannot contain Rice project entries")
		end
		current = child
	end
	return current
end

local function createScript(kind)
	if kind == "server" then
		return Instance.new("Script")
	elseif kind == "client" then
		return Instance.new("LocalScript")
	elseif kind == "module" then
		return Instance.new("ModuleScript")
	end
	error("Unsupported script kind: " .. tostring(kind))
end

local function setScriptSource(script, source)
	sourceEchoes[script] = source
	local ok, err = pcall(function()
		ScriptEditorService:UpdateSourceAsync(script, function()
			return source
		end)
	end)
	if not ok then
		local fallbackOk, fallbackError = pcall(function()
			script.Source = source
		end)
		if not fallbackOk then
			sourceEchoes[script] = nil
			error(tostring(err) .. "; fallback failed: " .. tostring(fallbackError))
		end
	end
end

local function suppressSubtree(instance)
	suppressedInstances[instance] = true
	for _, descendant in instance:GetDescendants() do
		suppressedInstances[descendant] = true
	end
end

local function applyChange(change)
	local path = change.path
	if type(path) ~= "table" or #path == 0 then
		error("Invalid instance path")
	end

	if change.op == "delete" then
		local existing = findPath(path)
		if existing then
			suppressSubtree(existing)
			existing:Destroy()
		end
		return
	end

	if change.op == "mkdir" then
		local existing = findPath(path)
		if existing then
			if not existing:IsA("Folder") then
				error(table.concat(path, ".") .. " already exists and is not a Folder")
			end
			return
		end
		local folder = Instance.new("Folder")
		folder.Name = path[#path]
		suppressedInstances[folder] = true
		local parentPath = table.clone(path)
		table.remove(parentPath)
		folder.Parent = parentFor(parentPath)
		return
	end

	if change.op ~= "write" then
		error("Unsupported operation: " .. tostring(change.op))
	end

	local classByKind = {
		server = "Script",
		client = "LocalScript",
		module = "ModuleScript",
	}
	local wantedClass = classByKind[change.kind]
	if not wantedClass or type(change.source) ~= "string" then
		error("Invalid script payload")
	end

	local parentPath = table.clone(path)
	local name = table.remove(parentPath)
	local parent = parentFor(parentPath)
	local script = parent:FindFirstChild(name)
	if script and script.ClassName ~= wantedClass then
		suppressSubtree(script)
		script:Destroy()
		script = nil
	end
	if not script then
		script = createScript(change.kind)
		script.Name = name
		suppressedInstances[script] = true
		script.Parent = parent
	end
	setScriptSource(script, change.source)
	watchScript(script)
end

local function applyChanges(changes)
	local failures = {}
	for _, change in changes do
		local ok, err = pcall(applyChange, change)
		if not ok then
			table.insert(failures, table.concat(change.path or {}, ".") .. ": " .. tostring(err))
		end
	end
	if #failures > 0 then
		setStatus("Sync issue: " .. table.concat(failures, "; "), true)
		return false
	end
	return true
end

local function mountChange(instance, operation)
	if suppressedInstances[instance] then
		suppressedInstances[instance] = nil
		if instance.Parent and (instance:IsA("Folder") or isScript(instance)) then
			watchInstance(instance)
		end
		return
	end
	local path = pathFor(instance)
	if not path then
		return
	end

	if instance:IsA("Folder") then
		watchInstance(instance)
		queueChange({
			op = if operation == "delete" then "delete" else "mkdir",
			path = path,
			kind = "folder",
		})
	elseif isScript(instance) then
		if operation == "delete" then
			queueChange({ op = "delete", path = path, kind = kindFor(instance) })
		else
			watchScript(instance)
			queueScript(instance)
		end
	end
end

local function sourcemapNode(instance)
	local children = {}
	for _, child in instance:GetChildren() do
		table.insert(children, sourcemapNode(child))
	end
	return {
		name = instance.Name,
		className = instance.ClassName,
		children = children,
	}
end

local sourcemapNameConnections = setmetatable({}, { __mode = "k" })
local function watchSourcemapInstance(instance)
	if sourcemapNameConnections[instance] then
		return
	end
	sourcemapNameConnections[instance] = instance:GetPropertyChangedSignal("Name"):Connect(function()
		if connected and scheduleSourcemap then
			scheduleSourcemap()
		end
	end)
end

scheduleSourcemap = function()
	if not connected or sourcemapScheduled then
		return
	end
	sourcemapScheduled = true
	task.delay(SOURCEMAP_DELAY, function()
		sourcemapScheduled = false
		if not connected then
			return
		end

		local ok, result = pcall(function()
			return request("POST", "/sourcemap", { tree = sourcemapNode(game) })
		end)
		if not ok then
			setStatus("Sourcemap update failed: " .. tostring(result), true)
		elseif result.ok ~= true then
			setStatus("Sourcemap rejected: " .. table.concat(result.errors or {}, "; "), true)
		else
			setStatus("Connected - sourcemap updated")
		end
	end)
end

local function connect()
	if connected then
		return
	end
	connected = true
	connectionGeneration += 1
	local generation = connectionGeneration
	connectButton.Text = "Disconnect"
	connectButton.BackgroundColor3 = Color3.fromRGB(145, 68, 68)
	plugin:SetSetting("RiceSyncUrl", endpoint.Text)

	task.spawn(function()
		local ok, snapshot = pcall(function()
			return request("GET", "/snapshot")
		end)
		if generation ~= connectionGeneration then
			return
		end
		if not ok then
			connected = false
			connectButton.Text = "Connect"
			connectButton.BackgroundColor3 = Color3.fromRGB(52, 126, 87)
			setStatus("Connection failed: " .. tostring(snapshot), true)
			return
		end
		if generation ~= connectionGeneration then
			return
		end
		mounts = snapshot.mounts or {}
		sequence = snapshot.seq or 0
		local applied = applyChanges(snapshot.changes or {})
		if not connected then
			return
		end

		for _, descendant in game:GetDescendants() do
			watchSourcemapInstance(descendant)
			if pathFor(descendant) then
				watchInstance(descendant)
			end
		end

		table.insert(connections, game.DescendantAdded:Connect(function(instance)
			if connected then
				watchSourcemapInstance(instance)
				mountChange(instance, "add")
				scheduleSourcemap()
			end
		end))
		table.insert(connections, game.DescendantRemoving:Connect(function(instance)
			if connected then
				mountChange(instance, "delete")
				local nameConnection = sourcemapNameConnections[instance]
				if nameConnection then
					nameConnection:Disconnect()
					sourcemapNameConnections[instance] = nil
				end
				scheduleSourcemap()
			end
		end))
		table.insert(connections, ScriptEditorService.TextDocumentDidChange:Connect(function(document)
			if not connected then
				return
			end
			local success, script = pcall(function()
				return document:GetScript()
			end)
			if success and script and pathFor(script) then
				queueScript(script)
			end
		end))

		if applied then
			setStatus("Connected to " .. tostring(snapshot.name or "project"))
		end
		scheduleSourcemap()
		local pendingKey = next(queuedChanges)
		if pendingKey then
			queueChange(queuedChanges[pendingKey])
		end
		while connected and generation == connectionGeneration do
			local pollOk, update = pcall(function()
				return request("GET", "/poll?since=" .. tostring(sequence))
			end)
			if not connected or generation ~= connectionGeneration then
				break
			end
			if not pollOk then
				setStatus("Polling failed: " .. tostring(update), true)
				task.wait(2)
			else
				if update.changes and #update.changes > 0 then
					applyChanges(update.changes)
				end
				sequence = update.seq or sequence
				if connected and status.TextColor3 ~= Color3.fromRGB(255, 139, 139) then
					setStatus("Connected to " .. tostring(snapshot.name or "project"))
				end
			end
		end
	end)
end

local function disconnect()
	connected = false
	connectionGeneration += 1
	for _, connection in connections do
		connection:Disconnect()
	end
	table.clear(connections)
	for _, connection in sourcemapNameConnections do
		connection:Disconnect()
	end
	table.clear(sourcemapNameConnections)
	connectButton.Text = "Connect"
	connectButton.BackgroundColor3 = Color3.fromRGB(52, 126, 87)
	setStatus("Not connected")
end

toggleButton.Click:Connect(function()
	widget.Enabled = not widget.Enabled
end)

connectButton.Activated:Connect(function()
	if connected then
		disconnect()
	else
		connect()
	end
end)

plugin.Unloading:Connect(disconnect)
