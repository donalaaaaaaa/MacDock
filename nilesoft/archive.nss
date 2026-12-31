// 7-Zip native Liquid Glass extract & compress menu (auto-discovers 7-Zip path from Registry)
$z7_hk = reg.get('HKLM\SOFTWARE\7-Zip', 'Path')
$z7_cu = reg.get('HKCU\SOFTWARE\7-Zip', 'Path')
$z7_dir = if(path.exists(path.join(z7_hk, '7zG.exe')), z7_hk, if(path.exists(path.join(z7_cu, '7zG.exe')), z7_cu, 'C:\Program Files\7-Zip'))
$z7g = path.join(z7_dir, '7zG.exe')
$z7fm = path.join(z7_dir, '7zFM.exe')
$has_7z = path.exists(z7g)

// Remove duplicate legacy 7-Zip COM handler when native glass 7-Zip menu is active
modify(type='file|dir' where=has_7z find='7-Zip' vis=vis.remove)

menu(where=has_7z type='file|dir' mode='multiple' title='7-Zip' image=z7fm sep='both')
{
	$arc_name = if(sel.count > 1, sel.parent.name, sel.title)

	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到当前文件夹'
		image=\uE118
		cmd=z7g
		args='x "' + sel.path + '" -o"' + sel.parent + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到 ' + sel.title + ' 文件夹'
		image=\uE197
		cmd=z7g
		args='x "' + sel.path + '" -o"' + path.join(sel.parent, sel.title) + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='用 7-Zip 打开压缩包'
		image=z7fm
		cmd=z7fm
		args='"' + sel.path + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='测试压缩包'
		image=\uE0E7
		sep='after'
		cmd=z7g
		args='t "' + sel.path + '"')

	item(mode='multiple'
		title='压缩为 "' + arc_name + '.zip"'
		image=\uE118
		cmd=z7g
		args='a -tzip "' + path.join(sel.parent, arc_name + '.zip') + '" ' + sel(true))
	item(mode='multiple'
		title='压缩为 "' + arc_name + '.7z"'
		image=\uE118
		cmd=z7g
		args='a -t7z "' + path.join(sel.parent, arc_name + '.7z') + '" ' + sel(true))
}
