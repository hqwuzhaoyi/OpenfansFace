"""Synthetic vectors only: preserve cache-only reference people across valid moves."""
import hashlib,json,os,sqlite3,sys,tempfile,unittest,uuid
from pathlib import Path
from unittest.mock import patch
import numpy as np
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'maintenance'))
from processing_store import connect
from processing_publication import PublicationError
from processing_faces import FACE_VERSION,save_npz,cache_path,build_references,capture_references,reference_features,compute_staged_references,score_face_candidates

class ReferenceTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory(prefix='marked-reference19-')
        self.base=Path(self.tmp.name)/'base';self.base.mkdir()
        self.root=Path(self.tmp.name)/'media';self.root.mkdir()
        self.file=self.root/'before.mp4';self.file.write_bytes(b'synthetic-media')
        self.vid='stable-fixture-video';self.run=str(uuid.uuid4())
        self.con=connect(self.base)
        self.con.execute('CREATE TABLE _face_admin_processing_results(id TEXT PRIMARY KEY,signature TEXT,result TEXT)')
        self.con.commit()
        with sqlite3.connect(self.base/'faces.db') as db:
            db.executescript('CREATE TABLE videos(vid TEXT PRIMARY KEY,path TEXT); CREATE TABLE faces(vid TEXT,score REAL,emb BLOB,thumb TEXT)')
            db.execute('INSERT INTO videos VALUES (?,?)',(self.vid,str(self.file)))
        (self.base/'integration-queue.json').write_text(json.dumps([{'vid':self.vid,'creator':'Cache Only Person'}]))
        self.vectors=np.zeros((6,512),np.float32);self.vectors[:,0]=1
        self.cache=self.base/'processing/attempts'/self.run/'features.npz'
        self.stat=self.file.stat()
        save_npz(self.cache,embeddings=self.vectors,thumbs=np.asarray([],dtype=str),timestamps=np.asarray([]),
                 version=FACE_VERSION,path=str(self.file),size=self.stat.st_size,mtime_ns=str(self.stat.st_mtime_ns),source_dev=self.stat.st_dev,source_ino=self.stat.st_ino)
        self.receipt={'ok':True,'accepted':True,'vid':self.vid,'data':{'face':{'version':FACE_VERSION,'feature_cache':str(self.cache),'feature_cache_sha256':hashlib.sha256(self.cache.read_bytes()).hexdigest(),
            'source_identity':{'dev':str(self.stat.st_dev),'ino':str(self.stat.st_ino)}}}}
        self.con.execute('INSERT INTO _face_admin_processing_results VALUES (?,?,?)',(self.run,'fixture',json.dumps(self.receipt)));self.con.commit()

    def tearDown(self):self.con.close();self.tmp.cleanup()

    def build(self):
        with patch('processing_faces.native',return_value={'version':'a'*64}):
            return build_references(self.base,self.root)

    def test_cache_only_reference_requires_native_proof_for_a_changed_path(self):
        self.assertEqual(self.build()['people'],1)
        archived=self.root/'pikpak/creators/Cache Only Person/after.mp4';archived.parent.mkdir(parents=True)
        self.file.rename(archived)
        with sqlite3.connect(self.base/'faces.db') as db:db.execute('UPDATE videos SET path=? WHERE vid=?',(str(archived),self.vid))
        (self.base/'integration-queue.json').write_text('[]')
        (self.base/'archive-history.json').write_text(json.dumps([{'vid':self.vid,'creator':'Cache Only Person','dst':str(archived)}]))
        # A manual path rewrite has no committed native receipt. Valid native
        # rename/archive/copy chains are covered by the actual HTTP fixtures.
        self.assertEqual(self.build()['people'],0)
        self.assertEqual(len(reference_features(self.base,self.vid,archived)),0)
        # Same size and preserved mtime still cannot turn a replaced inode into the old file.
        archived.unlink();archived.write_bytes(b'synthetic-media')
        import os
        os.utime(archived,ns=(self.stat.st_atime_ns,self.stat.st_mtime_ns))
        self.assertEqual(self.build()['people'],0)

    def test_tampered_or_unaccepted_cache_cannot_promote(self):
        self.cache.write_bytes(self.cache.read_bytes()+b'tamper')
        self.assertEqual(self.build()['people'],0)
        self.con.execute('DELETE FROM _face_admin_processing_results');self.con.commit()
        self.assertEqual(self.build()['people'],0)

    def test_legacy_cache_requires_exact_current_fingerprint_path_and_model(self):
        self.con.execute('DELETE FROM _face_admin_processing_results');self.con.commit()
        legacy=cache_path(self.base,self.vid)
        def save(**overrides):
            data=dict(embeddings=self.vectors,version=FACE_VERSION,path=str(self.file),size=self.stat.st_size,mtime_ns=str(self.stat.st_mtime_ns));data.update(overrides);save_npz(legacy,**data)
        save();self.assertEqual(self.build()['people'],1)
        for changed in ({'size':999},{'mtime_ns':'1'},{'path':'/old/path.mp4'},{'version':'old-model'}):
            with self.subTest(changed=changed):save(**changed);self.assertEqual(self.build()['people'],0)

    def test_video_track_pooling_resists_single_video_frame_hijack_and_poisoned_anchor(self):
        true_vec=np.zeros(512,np.float32);true_vec[1]=1.0
        hijack_vec=np.zeros(512,np.float32);hijack_vec[2]=1.0
        with sqlite3.connect(self.base/'faces.db') as db:
            db.execute('DELETE FROM faces');db.execute('DELETE FROM videos')
            # 1 polluted video with 18 frames + poisoned report.json anchor
            db.execute('INSERT INTO videos VALUES (?,?)',('polluted-vid','/media/p.mp4'))
            for i in range(18):
                db.execute('INSERT INTO faces VALUES (?,?,?,?)',('polluted-vid',0.95,hijack_vec.tobytes(),'poison.jpg' if i==0 else f'p{i}.jpg'))
            # 3 genuine videos with 2 frames each
            for v_idx in range(3):
                vid=f'true-vid-{v_idx}'
                db.execute('INSERT INTO videos VALUES (?,?)',(vid,f'/media/t{v_idx}.mp4'))
                for f_idx in range(2):
                    db.execute('INSERT INTO faces VALUES (?,?,?,?)',(vid,0.85,true_vec.tobytes(),f't{v_idx}_{f_idx}.jpg'))
        (self.base/'report.json').write_text(json.dumps({'identities':[{'name':'TargetPerson','rep_thumb':'poison.jpg'}]}))
        assigned={'polluted-vid':'TargetPerson','true-vid-0':'TargetPerson','true-vid-1':'TargetPerson','true-vid-2':'TargetPerson'}
        staged=compute_staged_references(self.base,self.root,{'input_version':'v1','assigned':assigned})
        with np.load(staged['staged_path'],allow_pickle=False) as refs:
            names,embs=refs['names'],refs['embeddings']
        Path(staged['staged_path']).unlink(missing_ok=True)
        self.assertEqual(list(names),['TargetPerson'])
        self.assertGreater(float(embs[0]@true_vec),0.99)
        self.assertLess(float(embs[0]@hijack_vec),0.05)
        matches=score_face_candidates(np.stack([true_vec,true_vec]),['a.jpg','b.jpg'],[1.0,2.0],names,embs)
        self.assertEqual(len(matches),1)
        self.assertEqual(matches[0]['name'],'TargetPerson')

    def test_build_references_short_circuits_when_state_valid_and_npz_exists(self):
        ref_file=self.base/'processing/references.npz'
        save_npz(ref_file,names=np.asarray([],dtype=str),embeddings=np.zeros((0,512),np.float32),version='ref-v1',input_version='iv-1')
        expected_refs={'version':'ref-v1','input_version':'iv-1','people':7,'templates':11,'sha256':'abc'}
        calls=[]
        def fake_native(command,body=None,**kwargs):
            calls.append((command,body))
            if command=='processing-reference-state':
                return {'ok':True,'valid':True,'input_version':'iv-1','assigned':{},'references':expected_refs}
            raise AssertionError(f'unexpected native call: {command}')
        with patch.dict(os.environ,{'FILE_OPERATIONS_RUST_URL':'http://127.0.0.1:8930'}),patch('processing_faces.native',side_effect=fake_native),patch('processing_faces._stage_references',side_effect=AssertionError('must not recompute valid references')):
            result=build_references(self.base,self.root)
        self.assertEqual(result,expected_refs)
        self.assertEqual(calls,[('processing-reference-state',{})])

        # If references.npz is missing on disk despite valid=True, rebuild must still proceed.
        ref_file.unlink()
        rebuild_calls=[]
        def fake_native_rebuild(command,body=None,**kwargs):
            rebuild_calls.append(command)
            if command=='processing-reference-state':
                return {'ok':True,'valid':True,'input_version':'iv-1','assigned':{},'references':expected_refs}
            if command=='processing-publish-references':
                return {'version':'ref-v2','input_version':'iv-1','people':0,'templates':0}
            raise AssertionError(f'unexpected native call: {command}')
        with patch.dict(os.environ,{'FILE_OPERATIONS_RUST_URL':'http://127.0.0.1:8930'}),patch('processing_faces.native',side_effect=fake_native_rebuild),patch('processing_faces._stage_references',return_value={'staged_path':'/tmp/s.npz','sha256':'s','version':'ref-v2','input_version':'iv-1','people':0,'templates':0}) as stage_mock:
            rebuilt=build_references(self.base,self.root)
        self.assertEqual(stage_mock.call_count,1)
        self.assertEqual(rebuild_calls,['processing-reference-state','processing-publish-references'])
        self.assertEqual(rebuilt['version'],'ref-v2')

    def test_capture_references_avoids_redundant_analysis_state(self):
        ref_file=self.base/'processing/references.npz'
        save_npz(ref_file,names=np.asarray([],dtype=str),embeddings=np.zeros((0,512),np.float32),version='ref-v1',input_version='iv-1')
        task={'vid':self.vid,'run_id':str(uuid.uuid4())}
        commands=[]
        def fake_native_valid(command,body=None,**kwargs):
            commands.append(command)
            if command=='processing-reference-state':
                return {'ok':True,'valid':True,'input_version':'iv-1','assigned':{},'references':{'version':'ref-v1','input_version':'iv-1','people':1,'templates':1}}
            raise AssertionError(f'unexpected native call: {command}')
        with patch.dict(os.environ,{'FILE_OPERATIONS_RUST_URL':'http://127.0.0.1:8930'}),patch('processing_faces.native',side_effect=fake_native_valid),patch('processing_faces._stage_references',side_effect=AssertionError('must not recompute')):
            capture_references(task,self.base,self.root)
        self.assertEqual(commands,['processing-reference-state'])
        self.assertNotIn('analysis-state',commands)
        self.assertEqual(task['_reference_input_version'],'iv-1')
        self.assertTrue(Path(task['_references_path']).is_file())

        # Stale state rebuilds once without calling analysis-state first.
        stale_commands=[]
        task2={'vid':self.vid,'run_id':str(uuid.uuid4())}
        def fake_native_stale(command,body=None,**kwargs):
            stale_commands.append(command)
            if command=='processing-reference-state':
                return {'ok':True,'valid':False,'input_version':'iv-2','assigned':{}}
            if command=='processing-publish-references':
                save_npz(ref_file,names=np.asarray([],dtype=str),embeddings=np.zeros((0,512),np.float32),version='ref-v2',input_version='iv-2')
                return {'version':'ref-v2','input_version':'iv-2','people':0,'templates':0}
            raise AssertionError(f'unexpected native call: {command}')
        with patch.dict(os.environ,{'FILE_OPERATIONS_RUST_URL':'http://127.0.0.1:8930'}),patch('processing_faces.native',side_effect=fake_native_stale),patch('processing_faces._stage_references',return_value={'staged_path':'/tmp/s.npz','sha256':'s','version':'ref-v2','input_version':'iv-2','people':0,'templates':0}):
            capture_references(task2,self.base,self.root)
        self.assertEqual(stale_commands,['processing-reference-state','processing-publish-references'])
        self.assertNotIn('analysis-state',stale_commands)
        self.assertEqual(task2['_reference_input_version'],'iv-2')

    def test_reference_features_tolerates_nfsv4_st_dev_shift_at_same_path(self):
        shifted_dev=self.stat.st_dev+1
        save_npz(self.cache,embeddings=self.vectors,thumbs=np.asarray([],dtype=str),timestamps=np.asarray([]),
                 version=FACE_VERSION,path=str(self.file),size=self.stat.st_size,mtime_ns=str(self.stat.st_mtime_ns),source_dev=shifted_dev,source_ino=self.stat.st_ino)
        self.receipt['data']['face']['feature_cache_sha256']=hashlib.sha256(self.cache.read_bytes()).hexdigest()
        self.receipt['data']['face']['source_identity']={'dev':str(shifted_dev),'ino':str(self.stat.st_ino)}
        self.con.execute('UPDATE _face_admin_processing_results SET result=? WHERE id=?',(json.dumps(self.receipt),self.run))
        self.con.commit()
        with patch('processing_faces.native',side_effect=AssertionError('same_origin with NFS st_dev shift must not invoke reference-relocation')):
            feats=reference_features(self.base,self.vid,self.file)
        self.assertEqual(len(feats),6)

        # Mismatched inode at same path still requires relocation verification (not same_origin).
        bad_ino=self.stat.st_ino+1
        save_npz(self.cache,embeddings=self.vectors,thumbs=np.asarray([],dtype=str),timestamps=np.asarray([]),
                 version=FACE_VERSION,path=str(self.file),size=self.stat.st_size,mtime_ns=str(self.stat.st_mtime_ns),source_dev=shifted_dev,source_ino=bad_ino)
        self.receipt['data']['face']['feature_cache_sha256']=hashlib.sha256(self.cache.read_bytes()).hexdigest()
        self.receipt['data']['face']['source_identity']={'dev':str(shifted_dev),'ino':str(bad_ino)}
        self.con.execute('UPDATE _face_admin_processing_results SET result=? WHERE id=?',(json.dumps(self.receipt),self.run))
        self.con.commit()
        reloc_calls=[]
        def deny_reloc(command,body=None,**kwargs):
            reloc_calls.append(command)
            raise PublicationError('stale',409,code='stale_preview')
        with patch('processing_faces.native',side_effect=deny_reloc):
            self.assertEqual(reference_features(self.base,self.vid,self.file),[])
        self.assertEqual(reloc_calls,['reference-relocation'])

    def test_reference_features_propagates_transient_publication_errors(self):
        archived=self.root/'pikpak/creators/Cache Only Person/moved.mp4';archived.parent.mkdir(parents=True)
        self.file.rename(archived)
        with patch('processing_faces.native',side_effect=PublicationError('writer busy',409,code='writer_busy')):
            with self.assertRaises(PublicationError) as ctx:
                reference_features(self.base,self.vid,archived)
            self.assertEqual(ctx.exception.code,'writer_busy')
        with patch('processing_faces.native',side_effect=PublicationError('service unavailable',503)):
            with self.assertRaises(PublicationError) as ctx:
                reference_features(self.base,self.vid,archived)
            self.assertEqual(ctx.exception.status,503)
        with patch('processing_faces.native',side_effect=PublicationError('stale preview',409,code='stale_preview')):
            self.assertEqual(reference_features(self.base,self.vid,archived),[])

if __name__=='__main__':unittest.main()
